//! Resolve website content through the verified head. The provider supplies
//! only raw blocks, never file names, media types or the authority to serve.
use super::{hex, msg, sandbox::Fork, Replay, Result};
use files::{stored_chunk, Cid, Entry};
use psibase::{files_format as files, AccountNumber, Checksum256, CodeEntriesRow, DbId};
use psinode_native::db::Database;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

// Files tables at the pinned chain ABI (packages/user/Ipfs/service/src/lib.rs).
const PUBLISHED: u16 = 10;
const NODE_LINKS: u16 = 101;
const FOLDER_DATA: u16 = 102;
#[derive(psio::PsszPack, psio::PsszUnpack)]
struct Published {
    account: AccountNumber,
    folder: Checksum256,
}

struct Directory<'a> {
    db: &'a Database,
    ipfs: AccountNumber,
    // A single call is bounded even for shared, repeatedly linked subtrees.
    budget: usize,
}

impl Directory<'_> {
    fn charge(&mut self, n: usize) -> Result<()> {
        self.budget = self.budget.checked_sub(n).ok_or("Site metadata limit")?;
        Ok(())
    }
    fn row(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.db.kv_get_raw(DbId::Service, key).map_err(msg)
    }
    fn links(&self, table: u16, id: &[u8; 32]) -> Result<Vec<u8>> {
        let mut key = psio::to_key(&(self.ipfs, table));
        key.extend(id);
        self.row(&key)?
            .ok_or_else(|| format!("Missing Files object {}", hex(id)))
    }
    fn published(&self, account: AccountNumber) -> Result<Option<Cid>> {
        let k = psio::to_key(&psibase::code_entries_key(account));
        let named = match self.db.kv_get_raw(DbId::Native, &k).map_err(msg)? {
            None => None,
            Some(b) => CodeEntriesRow::canonical(&k, &b)
                .map_err(msg)?
                .entry(psibase::SITE_KIND)
                .copied(),
        };
        let held = self
            .row(&psio::to_key(&(self.ipfs, PUBLISHED, 0u8, account)))?
            .map(|raw| psibase::exact_pssz::<Published>(&raw).map_err(msg))
            .transpose()?;
        match (named, held) {
            (None, None) => Ok(None),
            (Some(hash), Some(row)) if row.folder == hash && row.account == account => {
                Ok(Some(Cid::node(hash.0)))
            }
            _ => Err(format!(
                "Files publication disagrees with @{account}'s code entry"
            )),
        }
    }
    fn file(
        &mut self,
        digest: &[u8; 32],
        depth: u8,
        chunks: &mut Vec<([u8; 32], u32)>,
    ) -> Result<()> {
        self.charge(128)?;
        if depth > 8 {
            return Err("Unreasonable Files tree depth".into());
        }
        if let Some(row) = self.row(&stored_chunk::row_key(self.ipfs.value, digest))? {
            let leaf = stored_chunk::read_row(&row).ok_or("Invalid Files chunk")?;
            if leaf.hash != *digest || leaf.size as usize > files::CHUNK {
                return Err("Invalid Files leaf".into());
            }
            chunks.push((leaf.hash, leaf.size));
            return Ok(());
        }
        let links = self.links(NODE_LINKS, digest)?;
        if links.len() > files::MAX_LINKS * 32 + 16 {
            return Err("Oversize Files node".into());
        }
        let children: Vec<[u8; 32]> = psibase::exact_pssz(&links).map_err(msg)?;
        if children.is_empty() || children.len() > files::MAX_LINKS {
            return Err("Invalid Files link count".into());
        }
        for hash in children {
            self.file(&hash, depth + 1, chunks)?;
        }
        Ok(())
    }
    fn directory(
        &mut self,
        path: &str,
        cid: Cid,
        depth: usize,
        out: &mut Vec<Value>,
    ) -> Result<u64> {
        if depth > files::MAX_DEPTH {
            return Err("Excessive site depth".into());
        }
        let packed = self.links(FOLDER_DATA, &cid.digest)?;
        self.charge(packed.len() + 1)?;
        let folder: files::StoredFolder = psibase::exact_pssz(&packed).map_err(msg)?;
        let entries = folder
            .0
            .into_iter()
            .map(|(name, val)| {
                Ok(Entry {
                    name: String::from_utf8(name.0).map_err(msg)?,
                    cid: Cid::from_bytes(&val.id).ok_or("Invalid file CID")?,
                    tsize: val.size,
                    kind: val.kind,
                    encoding: val.encoding,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(reason) = files::folder_fault(&entries) {
            return Err(reason.into());
        }
        let (actual, tsize) = files::folder_id(&entries);
        if actual != cid {
            return Err(format!("Wrong directory digest for {path}"));
        }
        for entry in entries {
            let name = format!("{path}/{}", entry.name);
            self.charge(name.len() + 192)?;
            if entry.kind == files::FOLDER {
                if self.directory(&name, entry.cid, depth + 1, out)? != entry.tsize {
                    return Err("Inconsistent folder size".into());
                }
            } else {
                let mut parts = Vec::new();
                self.file(&entry.cid.digest, 0, &mut parts)?;
                let (file, nodes) = files::build_tree(&parts);
                let bytes: u64 = parts.iter().map(|(_, n)| u64::from(*n)).sum();
                if file != entry.cid
                    || nodes.last().map(|n| n.tsize).unwrap_or(bytes) != entry.tsize
                {
                    return Err(format!("Inconsistent chunk links for {name}"));
                }
                let chunks = parts
                    .into_iter()
                    .map(|(hash, n)| json!({"cid":Cid::raw(hash).to_string(),"bytes":n}))
                    .collect::<Vec<_>>();
                out.push(json!({"path":name,"cid":file.to_string(),"bytes":bytes,"chunks":chunks,
                    "encoding":files::encoding_name(entry.encoding),"type":files::content_type_of(&entry.name)}));
            }
        }
        Ok(tsize)
    }
}

// With a private fork the catalog is read at the fork's head: a site the
// fork published is served as one of the checkpoint's is. The reply names
// the fork's reference block, as a query's does.
pub(super) fn catalog(r: &Replay, fork: Option<&Fork>, input: &[u8]) -> Result<Value> {
    r.finish(r.height == r.through)?;
    if input.len() > 4096 {
        return Err("Site request too large".into());
    }
    let names: BTreeSet<String> = serde_json::from_slice(input).map_err(msg)?;
    let (head, height, id) = match fork {
        Some(f) => (
            f.head.clone(),
            f.signing.headNum,
            hex(&f.signing.refBlockId),
        ),
        None => (
            r.system.shared_database.get_head(),
            r.height,
            hex(r.prev.block_id()),
        ),
    };
    let db = Database::new(r.system.shared_database.clone(), head);
    let _read = db.start_read().map_err(msg)?;
    let mut directory = Directory {
        db: &db,
        ipfs: "ipfs".parse().map_err(msg)?,
        budget: 16 << 20,
    };
    let mut sites = Map::new();
    let mut missing = Vec::new();
    for name in names {
        let account: AccountNumber = name.parse().map_err(msg)?;
        if account.value == 0 || account.to_string() != name {
            return Err(format!("Invalid site account {name}"));
        }
        if let Some(cid) = directory.published(account)? {
            let mut entries = Vec::new();
            directory.directory("", cid, 0, &mut entries)?;
            sites.insert(name, json!({"cid":cid.to_string(),"files":entries}));
        } else {
            missing.push(name)
        }
    }
    Ok(json!({"height":height,"id":id,"sites":sites,"missing":missing,"sandbox":fork.is_some()}))
}
