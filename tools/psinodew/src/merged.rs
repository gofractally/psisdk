//! Authenticated fast start. No state escapes this module until the native
//! set loader accepts the directory and the tail links to the proven reveal.
use super::{finality::Verifier, hex, msg, proof, state, Replay, Result};
use psibase::{Block, BlockHeader, Checksum256, SignedBlock};
use psinode_native::{
    db::{Database, OwnedSession, SharedDatabase},
    fork_db::BlockHeaderState,
    state_delta::{stream::Stream, Reader, CHUNK},
    state_delta_set::{made_of, set_directory, set_id, Entry, Kind},
    state_deltas::{finish_join, finish_streamed_set, Applied, StreamHead, SET_WITHIN_CHANGE},
    system_context::SystemContext,
    vm_engine::WasmCache,
};
use psinode_storage::{DatabaseConfig, OpenMode};
use serde_json::{json, Value};
use std::{path::Path, rc::Rc};

const LIMIT: usize = 32 << 20;

pub(super) struct Bootstrap {
    chain: Checksum256,
    policy: Checksum256,
    verified: proof::Verified,
    successor: Option<BlockHeader>,
    import: Option<Import>,
}

impl Bootstrap {
    pub fn begin(input: &[u8]) -> Result<Self> {
        if input.len() <= 68 || input.len() > LIMIT + 68 {
            return Err("Invalid set proof length".into());
        }
        let chain = input[..32].try_into().unwrap();
        let policy = input[32..64].try_into().unwrap();
        let before = u32::from_le_bytes(input[64..68].try_into().unwrap());
        if psibase::get_block_num(&chain) != 2 || policy == [0; 32] {
            return Err("Missing genesis pins".into());
        }
        // The light validator writes scratch revisions. Never use the
        // replay store (including a previous failed attempt) for this.
        let shared = SharedDatabase::open(
            Path::new(""),
            &DatabaseConfig::with_sizes(32 << 20),
            OpenMode::Temporary,
        )
        .map_err(msg)?;
        let system = Rc::new(SystemContext::new(
            shared,
            WasmCache::new(32, None).map_err(msg)?,
        ));
        let verified = proof::verify(&system, chain, policy, &input[68..])?;
        if verified.through < 2
            || verified.through >= before
            || verified.reveal <= verified.through
            || psibase::get_block_num(&verified.reveal_id) != verified.reveal
        {
            return Err("Delta proof outside requested checkpoint range".into());
        }
        Ok(Self {
            chain,
            policy,
            verified,
            successor: None,
            import: None,
        })
    }

    pub fn info(&self) -> Value {
        let v = &self.verified;
        json!({"through":v.through,"id":hex(&v.id),"reveal":v.reveal,
            "revealId":hex(&v.reveal_id),"proven":v.proven,"changes":v.changes,"handoff":v.handoff})
    }

    pub fn successor(&mut self, data: &[u8]) -> Result<()> {
        let block: SignedBlock = psibase::exact_pssz(data).map_err(msg)?;
        let h = &block.block.header;
        if self.successor.is_some()
            || block.block != Block::header_only(h.clone())
            || h.blockNum != self.verified.through + 1
        {
            return Err("Expected the checkpoint successor".into());
        }
        self.successor = Some(block.block.header);
        Ok(())
    }

    // All writes are speculative until the directory, successor, and
    // contiguous chain up to the authenticated reveal have been checked.
    pub fn open(&mut self, directory: &[u8]) -> Result<()> {
        if self.import.is_some() || self.successor.is_none() {
            return Err("Unexpected set directory".into());
        }
        if directory.len() > 8 << 20 || set_id(directory) != self.verified.id {
            return Err("Delta directory differs from attested ID".into());
        }
        let v = &self.verified;
        let replay = Replay::empty(self.chain, v.reveal_id, v.reveal - 1)?;
        let shared = &replay.system.shared_database;
        let database = Rc::new(Database::new(shared.clone(), shared.get_head()));
        let session = database
            .start_write_owned(replay.writer.clone())
            .map_err(msg)?;
        if database
            .kv_get_raw(
                psibase::StatusRow::DB,
                &psio::to_key(&psibase::status_key()),
            )
            .map_err(msg)?
            .is_some()
        {
            return Err("Cannot overwrite a populated state".into());
        }
        self.import = Some(Import {
            session,
            database,
            replay,
            directory: directory.to_vec(),
            offset: 0,
            files: 0,
            through: v.through,
            total: Applied {
                first_block: 2,
                last_block: 1,
                ..Applied::default()
            },
            decoder: Stream::default(),
            file: File::default(),
            own: false,
        });
        Ok(())
    }

    pub fn chunk(&mut self, data: &[u8], own: bool) -> Result<()> {
        let import = self.import.as_mut().ok_or("Missing set directory")?;
        if own {
            let size = self
                .successor
                .as_ref()
                .and_then(|h| h.previousDelta)
                .ok_or("Missing checkpoint delta commitment")?
                .size;
            import.head(data, size)
        } else {
            import.chunk(data)
        }
    }

    pub fn finish(&mut self) -> Result<Option<(Replay, Verifier, usize)>> {
        let v = &self.verified;
        let Import {
            mut replay,
            database,
            session,
            total,
            files,
            file,
            own,
            ..
        } = self.import.take().ok_or("Missing set")?;
        if !own || file.chunks.is_empty() {
            return Err("Missing checkpoint delta".into());
        }
        let head = StreamHead {
            reference: made_of(&file.chunks).reference,
            next_header: self
                .successor
                .as_ref()
                .ok_or("Missing checkpoint successor")?,
            first_block: v.through,
            last_block: v.through,
        };
        let join = match finish_streamed_set(
            &replay.system,
            &replay.writer,
            &database,
            session,
            total,
            v.through,
            head,
        ) {
            Ok(join) => join,
            Err(e) if msg(&e) == SET_WITHIN_CHANGE => return Ok(None),
            Err(e) => return Err(msg(e)),
        };
        drop(database);
        let shared = &replay.system.shared_database;
        let revision = shared.get_head();
        {
            let db = Database::new(shared.clone(), revision.clone());
            let _read = db.start_read().map_err(msg)?;
            let status = state::status(&db)?;
            if status.chainId != self.chain
                || status.head.as_ref() != Some(&join.head)
                || join.head.header.consensusState
                    != psibase::sha256(&psio::to_pssz(&status.consensus))
            {
                return Err("Merged state does not match the pinned chain or consensus".into());
            }
        }
        finish_join(&replay.system, &replay.writer, &join.head).map_err(msg)?;
        replay.height = v.through;
        replay.prev =
            BlockHeaderState::from_revision(join.head, &replay.system, revision).map_err(msg)?;
        replay
            .prev
            .load_auth_state(&replay.system, &replay.writer)
            .map_err(msg)?;
        // Recheck the successor under the imported authority and require
        // this exact reveal, even if the provider supplies a later quorum.
        let mut verifier = Verifier::resume(&replay, self.policy, v.reveal_id)?;
        verifier.authenticate_ranges();
        Ok(Some((replay, verifier, files)))
    }
}

#[derive(Default)]
struct File {
    chunks: Vec<([u8; 32], u32)>,
    size: u64,
}

impl File {
    fn add(&mut self, bytes: &[u8], limit: u64) -> Result<()> {
        if bytes.is_empty()
            || bytes.len() > CHUNK
            || self
                .chunks
                .last()
                .is_some_and(|(_, n)| *n as usize != CHUNK)
        {
            return Err("Invalid IPFS chunk boundary".into());
        }
        self.size = self
            .size
            .checked_add(bytes.len() as u64)
            .filter(|n| *n <= limit)
            .ok_or("File exceeds its authenticated size")?;
        self.chunks
            .push((psibase::sha256(bytes).0, bytes.len() as u32));
        Ok(())
    }
}

struct Import {
    session: OwnedSession,
    database: Rc<Database>,
    replay: Replay,
    directory: Vec<u8>,
    offset: usize,
    files: usize,
    through: u32,
    total: Applied,
    decoder: Stream,
    file: File,
    own: bool,
}

impl Import {
    // A canonical delta directory has 17-byte range names and CIDv1
    // digests. Bound work *before* ingesting a file by its signed Tsize.
    // On completion compare the whole link using the native encoder.
    fn limit(&self) -> Result<u64> {
        let link = &self.directory[self.offset..];
        let invalid = "Missing or invalid delta directory link";
        if link.len() < 2 || link[0] != 0x12 {
            return Err(invalid.into());
        }
        let body = link.get(2..2 + link[1] as usize).ok_or(invalid)?;
        if body.len() < 59 || body.len() > 68 || body[57] != 0x18 {
            return Err(invalid.into());
        }
        let mut size = 0u64;
        for (i, b) in body[58..].iter().copied().enumerate() {
            if i == 9 && b > 1 {
                return Err(invalid.into());
            }
            size |= ((b & 127) as u64) << (7 * i);
            if b < 128 && i + 59 == body.len() {
                return Ok(size);
            }
            if b < 128 {
                break;
            }
        }
        Err(invalid.into())
    }

    fn close_file(&mut self) -> Result<()> {
        let range = self.decoder.result().map_err(msg)?;
        if range.first_block != self.total.last_block + 1 || range.last_block > self.through {
            return Err("Invalid merged delta range".into());
        }
        let entry = Entry {
            first: range.first_block,
            last: range.last_block,
            kind: Kind::Base,
            reserved: false,
            made: made_of(&self.file.chunks),
        };
        let encoded = set_directory(&[entry]);
        let link = &encoded[..encoded.len() - 4]; // omit the UnixFS directory suffix
        if !self.directory[self.offset..].starts_with(link) {
            return Err("Merged delta file differs from attested directory".into());
        }
        self.offset += link.len();
        self.files += 1;
        self.total.last_block = range.last_block;
        for (sum, n) in self.total.records.iter_mut().zip(range.records) {
            *sum += n;
        }
        self.decoder = Stream::default();
        self.file = File::default();
        Ok(())
    }

    fn chunk(&mut self, input: &[u8]) -> Result<()> {
        if self.own || input.len() < 9 {
            return Err("Unexpected merged chunk".into());
        }
        let file = u32::from_le_bytes(input[..4].try_into().unwrap()) as usize;
        let part = u32::from_le_bytes(input[4..8].try_into().unwrap()) as usize;
        if file == self.files + 1 && part == 0 {
            self.close_file()?;
        }
        if file != self.files || part != self.file.chunks.len() {
            return Err("Missing or reordered merged chunk".into());
        }
        let bytes = &input[8..];
        self.file.add(bytes, self.limit()?)?;
        if self.decoder.push(&self.database, bytes).map_err(msg)? != bytes.len() {
            return Err("Bytes after the end of a merged delta".into());
        }
        Ok(())
    }

    fn head(&mut self, data: &[u8], size: u64) -> Result<()> {
        if !self.own {
            self.close_file()?;
            if self.directory[self.offset..] != set_directory(&[])
                || self.total.last_block != self.through
            {
                return Err("Incomplete merged directory or range".into());
            }
            let header = Reader::new(data).map_err(msg)?;
            if header.first_block != self.through || header.last_block != self.through {
                return Err("Missing checkpoint block's own delta".into());
            }
            self.own = true;
        }
        // Only its reference belongs in this database. The checkpoint
        // already contains the effects of this block.
        self.file.add(data, size)
    }
}
