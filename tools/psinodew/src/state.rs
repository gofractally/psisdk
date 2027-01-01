use super::{msg, Replay, Result};
use psibase::{Checksum256, DbId, StateDeltaRef, StatusRow};
use psinode_native::{
    db::{ConstRevisionPtr, Database},
    fork_db::{self, BlockHeaderState},
    header_validation, native_functions, state_delta, state_deltas,
};
use sha2::{Digest, Sha256};
use std::rc::Rc;

const FORMAT: &[u8; 8] = b"PSNWST\x01\0";
type Metadata = (
    Checksum256,
    Checksum256,
    StateDeltaRef,
    Checksum256,
    Vec<Vec<u8>>,
);

pub(super) fn status(db: &Database) -> Result<StatusRow> {
    db.kv_get(StatusRow::DB, &psibase::status_key())
        .map_err(msg)?
        .ok_or_else(|| "Missing status row".into())
}

fn checksum(r: &Replay, revision: &ConstRevisionPtr) -> Result<Checksum256> {
    let _scan = super::Scan::begin();
    let sum = fork_db::build_state_checksum(&r.system, revision).map_err(msg)?;
    Ok(psibase::sha256(&psio::to_pssz(&sum)))
}

fn outgoing(r: &Replay, db: &Database, status: &StatusRow) -> Result<Vec<Vec<u8>>> {
    let mut extra = Vec::new();
    if status.consensus.next.is_some() {
        let keys = psibase::get_code_keys(&status.consensus.current.services);
        if !keys.is_empty() {
            let revision = db
                .get_prev_auth_services()
                .map_err(msg)?
                .ok_or("Missing outgoing consensus services")?;
            let old = Database::new(r.system.shared_database.clone(), revision);
            let _session = old.start_read().map_err(msg)?;
            for key in keys {
                let k = psio::to_key(&key);
                if db.kv_get_raw(DbId::Native, &k).map_err(msg)?.is_none() {
                    extra.push(
                        old.kv_get_raw(DbId::Native, &k)
                            .map_err(msg)?
                            .ok_or("Missing outgoing auth code")?,
                    );
                }
            }
        }
    }
    Ok(extra)
}

// The persisted byte format (including the digest over all bytes) is
// shared with earlier installs. Produce rows in key order using the native
// writer. Yield at a record boundary instead of buffering the whole state.
pub(super) struct Export {
    writer: Option<state_delta::Writer>,
    table: u32,
    from: Vec<u8>,
    hash: Sha256,
    footer: Vec<u8>,
}

impl Export {
    pub fn new(r: &Replay) -> Result<Self> {
        let shared = &r.system.shared_database;
        let revision = shared.get_head();
        let id = *revision.block_id().ok_or("No state to export")?;
        let reference = shared
            .get_delta_reference(&r.writer, &id)
            .map_err(msg)?
            .ok_or("Missing head delta reference")?;
        let db = Database::new(shared.clone(), revision.clone());
        let _session = db.start_read().map_err(msg)?;
        let status = status(&db)?;
        if status.chainId != r.chain
            || psibase::get_block_num(&id) != r.height
            || status.head.as_ref().map(|h| h.blockId) != Some(id)
        {
            return Err("Checkpoint does not match active head".into());
        }
        let meta: Metadata = (
            r.chain,
            id,
            reference,
            checksum(r, &revision)?,
            outgoing(r, &db, &status)?,
        );

        let mut footer = psio::to_pssz(&meta);
        let size = u32::try_from(footer.len()).map_err(msg)?;
        footer.extend_from_slice(&size.to_le_bytes());
        footer.extend_from_slice(FORMAT);
        Ok(Self {
            writer: Some(state_delta::Writer::new(2, r.height)),
            table: 0,
            from: Vec::new(),
            hash: Sha256::new(),
            footer,
        })
    }

    pub fn next(&mut self, r: &Replay) -> Result<Vec<u8>> {
        let writer = self.writer.as_mut().ok_or("Checkpoint already exported")?;
        let shared = &r.system.shared_database;
        let db = Database::new(shared.clone(), shared.get_head());
        let _session = db.start_read().map_err(msg)?;
        while self.table <= state_delta::LAST_DATABASE {
            let n = self.table;
            if let Some(table) = state_delta::database_of(n).filter(|t| state_delta::is_covered(*t))
            {
                let from = std::mem::take(&mut self.from);
                fork_db::events_rows(&db, table, &from, &mut |key, value| {
                    writer.put(n, key, value);
                    if writer.buffered() >= state_delta::CHUNK {
                        self.from.extend_from_slice(key);
                        self.from.push(0);
                        return Ok(false);
                    }
                    Ok(true)
                })
                .map_err(msg)?;
                if !self.from.is_empty() {
                    let part = writer.drain_bytes();
                    self.hash.update(&part);
                    return Ok(part);
                }
            }
            self.table += 1;
        }
        let mut part = self.writer.take().unwrap().finish();
        part.append(&mut self.footer);
        self.hash.update(&part);
        Ok(part)
    }

    pub fn digest(&self) -> Option<Checksum256> {
        self.writer
            .is_none()
            .then(|| Checksum256(self.hash.clone().finalize().into()))
    }
}

pub(super) fn export(r: &Replay) -> Result<Vec<u8>> {
    let mut cursor = Export::new(r)?;
    let mut result = Vec::new();
    while cursor.writer.is_some() {
        result.extend_from_slice(&cursor.next(r)?);
    }
    Ok(result)
}

fn unpack(bytes: &[u8]) -> Result<(&[u8], Metadata)> {
    let bytes = bytes
        .strip_suffix(FORMAT)
        .ok_or("Unknown checkpoint format")?;
    let (payload, length) = bytes
        .split_at_checked(
            bytes
                .len()
                .checked_sub(4)
                .ok_or("Missing checkpoint footer")?,
        )
        .ok_or("Checkpoint length")?;
    let n = u32::from_le_bytes(length.try_into().map_err(msg)?) as usize;
    let (base, footer) = payload.split_at(
        payload
            .len()
            .checked_sub(n)
            .ok_or("Truncated checkpoint metadata")?,
    );
    Ok((base, psibase::exact_pssz(footer).map_err(msg)?))
}

fn prepare_auth(r: &Replay, db: &Database, status: &StatusRow, extra: Vec<Vec<u8>>) -> Result<()> {
    let current = &status.consensus.current;
    let mut extra = extra.into_iter();
    if status.consensus.next.is_some() && !current.services.is_empty() {
        let shared = &r.system.shared_database;
        let source = Database::new(shared.clone(), shared.empty_revision());
        let _session = source.start_write(r.writer.clone()).map_err(msg)?;
        for key in psibase::get_code_keys(&current.services) {
            let k = psio::to_key(&key);
            let bytes = match db.kv_get_raw(DbId::Native, &k).map_err(msg)? {
                Some(bytes) => bytes,
                None => extra
                    .next()
                    .ok_or("Incomplete outgoing consensus services")?,
            };
            native_functions::verify_native_row_of_delta(&k, Some(&bytes)).map_err(msg)?;
            source.kv_put_raw(DbId::Native, &k, &bytes).map_err(msg)?;
        }
        let auth = Database::new(shared.clone(), shared.empty_revision());
        let _session = auth.start_write(r.writer.clone()).map_err(msg)?;
        header_validation::copy_services(&auth, &source, &current.services, &current.wasmConfig)
            .map_err(msg)?;
        let auth = auth.get_modified_revision().map_err(msg)?;
        db.set_prev_auth_services(Some(&auth)).map_err(msg)?;
    }
    if extra.next().is_some() {
        return Err("Unexpected outgoing consensus data".into());
    }
    Ok(())
}

// Restore in one private native write session. The digest, metadata,
// deployment root and ordered database digests are required before a
// revision can be exposed. Old fixed-size chunks may split any record.
pub(super) struct Import {
    session: psinode_native::db::OwnedSession,
    db: Rc<Database>,
    decoder: state_delta::stream::Stream,
    expected: Checksum256,
    hash: Sha256,
    footer: Vec<u8>,
}

impl Import {
    pub fn new(r: &Replay, expected: Checksum256) -> Result<Self> {
        let shared = &r.system.shared_database;
        if r.height != 1
            || r.last_header.is_some()
            || !r.headers.is_empty()
            || shared.get_head().block_id().is_some()
        {
            return Err("Checkpoint requires a fresh validator".into());
        }
        let db = Rc::new(Database::new(shared.clone(), shared.empty_revision()));
        let session = db.start_write_owned(r.writer.clone()).map_err(msg)?;
        Ok(Self {
            session,
            db,
            expected,
            hash: Sha256::new(),
            footer: Vec::new(),
            decoder: Default::default(),
        })
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Err("Empty checkpoint page".into());
        }
        self.hash.update(bytes);
        let n = self
            .decoder
            .push(&self.db, bytes)
            .map_err(|e| format!("Malformed checkpoint before digest verification: {e}"))?;
        if self.footer.len() + bytes.len() - n > 32 << 20 {
            return Err("Oversize checkpoint metadata".into());
        }
        self.footer.extend_from_slice(&bytes[n..]);
        Ok(())
    }

    pub fn finish(self, r: &mut Replay) -> Result<()> {
        let Self {
            session,
            db,
            expected,
            hash,
            footer,
            decoder,
        } = self;
        if Checksum256(hash.finalize().into()) != expected {
            return Err("Checkpoint digest mismatch".into());
        }
        let applied = decoder.result().map_err(msg)?;
        let (rest, (chain, id, reference, sum, extra)) = unpack(&footer)?;
        if !rest.is_empty() {
            return Err("Extra bytes before checkpoint metadata".into());
        }
        let shared = &r.system.shared_database;
        let height = psibase::get_block_num(&id);
        let tip = psibase::get_block_num(&r.tip);
        if chain != r.chain
            || height < 2
            || (height == 2 && id != chain)
            || height > tip
            || (height == tip && id != r.tip)
        {
            return Err("Checkpoint does not match chain or trusted tip".into());
        }
        if applied.first_block != 2
            || applied.last_block != height
            || applied.records[1] != 0
            || applied.records[2] != 0
        {
            return Err("Not a complete checkpoint base".into());
        }
        let status = status(&db)?;
        let head = status.head.as_ref().ok_or("No checkpoint head")?;
        if status.chainId != r.chain
            || head.blockId != id
            || head.header.blockNum != height
            || head.header.consensusState != psibase::sha256(&psio::to_pssz(&status.consensus))
        {
            return Err("Inconsistent checkpoint status".into());
        }
        fork_db::check_deployment_head(&db, head).map_err(msg)?;
        fork_db::verify_state_limits(&db).map_err(msg)?;
        prepare_auth(r, &db, &status, extra)?;
        let revision = session.finish_revision(&id).map_err(msg)?;
        if checksum(r, &revision)? != sum {
            return Err("Checkpoint state checksum mismatch".into());
        }
        let previous = BlockHeaderState::from_revision(head.clone(), &r.system, revision.clone())
            .map_err(msg)?;
        previous
            .load_auth_state(&r.system, &r.writer)
            .map_err(msg)?;
        shared
            .set_head_with_delta(&r.writer, revision, &reference)
            .map_err(msg)?;
        state_deltas::finish_join(&r.system, &r.writer, head).map_err(msg)?;
        r.prev = previous;
        r.height = height;
        Ok(())
    }
}

pub(super) fn restore(r: &mut Replay, bytes: &[u8], expected: &Checksum256) -> Result<()> {
    let mut import = Import::new(r, *expected)?;
    import.push(bytes)?;
    import.finish(r)
}
