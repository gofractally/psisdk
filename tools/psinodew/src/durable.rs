//! Versioned logical references only. No Wasm pointers, stacks, allocator
//! state or executable code enter the persistent database format.
use super::{hex, msg, pager, state, BlockHeaderState, Replay, Result};
use psinode_native::{db::Database, fork_db};
use serde_json::{json, Value};

const MAGIC: &[u8; 8] = b"PSNWDB\x01\0";

pub(super) fn seal(r: &Replay) -> Result<Vec<u8>> {
    r.finish(r.height == r.through)?;
    let roots = r.system.shared_database.durable_roots()?;
    let pages = pager::save_metadata()?;
    let mut data = Vec::new();
    data.extend(MAGIC);
    data.extend(r.chain);
    data.extend(r.tip);
    data.extend(r.through.to_le_bytes());
    data.extend(r.prev.block_id());
    data.extend(r.height.to_le_bytes());
    data.push((!r.system.verifies_transaction_proofs()) as u8);
    data.extend((pages.len() as u32).to_le_bytes());
    data.extend(pages);
    data.extend(roots);
    Ok(data)
}

pub(super) fn open(data: &[u8], hot: bool) -> Result<(Replay, Value)> {
    if data.len() < 117 || &data[..8] != MAGIC {
        return Err("Unsupported persistent database version".into());
    }
    let chain = data[8..40].try_into().unwrap();
    let tip = data[40..72].try_into().unwrap();
    let through = u32::from_le_bytes(data[72..76].try_into().unwrap());
    let id = &data[76..108];
    let height = u32::from_le_bytes(data[108..112].try_into().unwrap());
    let transition = data[112] == 1;
    let len = u32::from_le_bytes(data[113..117].try_into().unwrap()) as usize;
    if len >= data.len() - 117
        || height < 2
        || data[112] > 1
        || psibase::get_block_num(&chain) != 2
        || (through != 1 && through != height)
        || (transition && through != 1)
        || through >= psibase::get_block_num(&tip)
    {
        return Err("Invalid persistent database header".into());
    }
    let (directory, roots) = data[117..].split_at(len);
    let hints = pager::load_metadata(directory)?;
    psinode_storage::stage_open(roots.to_vec())?;
    let opened = Replay::empty(chain, tip, through);
    psinode_storage::clear_staged_open();
    let mut r = opened?;
    if transition {
        r.system.trust_producers_for_transaction_proofs();
    }
    let shared = r.system.shared_database.clone();
    let revision = shared.get_head();
    let db = Database::new(shared, revision.clone());
    let read = db.start_read().map_err(msg)?;
    let status = state::status(&db)?;
    let head = status.head.as_ref().ok_or("No persistent head")?;
    if status.chainId != chain
        || head.blockId.0[..] != *id
        || head.header.blockNum != height
        || head.header.consensusState != psibase::sha256(&psio::to_pssz(&status.consensus))
    {
        return Err("Inconsistent persistent head".into());
    }
    fork_db::check_deployment_head(&db, head).map_err(msg)?;
    drop(read);
    let previous =
        BlockHeaderState::from_revision(head.clone(), &r.system, revision).map_err(msg)?;
    previous
        .load_auth_state(&r.system, &r.writer)
        .map_err(msg)?;
    r.prev = previous;
    r.height = height;
    let delta = height == through;
    r.last_header = delta.then_some(tip);
    r.finish(delta)?;
    let prefetched = pager::finish_reopen(if hot { &hints } else { &[] })?;
    Ok((
        r,
        json!({"height":height,"id":hex(id),"chain":hex(&chain),"anchor":hex(&tip),
        "through":through,"transition":transition,"prefetched":prefetched}),
    ))
}
