//! Browser CFT and BFT header verification, sequential replay and authenticated delta joins.
mod assets;
mod durable;
mod finality;
mod merged;
mod message;
mod proof;
mod query;
mod sandbox;
mod state;
use psibase::{BlockHeader, Checksum256, SignedBlock};
use psinode_native::{
    db::{SharedDatabase, WriterPtr},
    fork_db::{build_state_checksum, execute_block, set_head_executed, BlockHeaderState},
    index_threads::{IndexThreads, Spawn},
    state_deltas::{apply_block_delta, finish_join, StateDeltas},
    system_context::SystemContext,
    vm_engine::WasmCache,
};
use psinode_storage::{pager, DatabaseConfig, OpenMode};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::VecDeque, path::Path, rc::Rc};
type Result<T> = std::result::Result<T, String>;
fn msg(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn hex(bytes: impl AsRef<[u8]>) -> String {
    psio::hex::to_hex(bytes.as_ref()).to_ascii_lowercase()
}

struct Replay {
    system: Rc<SystemContext>,
    writer: WriterPtr,
    prev: BlockHeaderState,
    chain: Checksum256,
    tip: Checksum256,
    through: u32,
    last_header: Option<Checksum256>,
    headers: VecDeque<BlockHeader>,
    height: u32,
}

impl Replay {
    fn new(input: &[u8]) -> Result<Self> {
        if input.len() != 68 {
            return Err("Expected chain ID, trusted head and delta boundary".into());
        }
        let chain: Checksum256 = input[..32].try_into().unwrap();
        let tip: Checksum256 = input[32..64].try_into().unwrap();
        let through = u32::from_le_bytes(input[64..].try_into().unwrap());
        if psibase::get_block_num(&chain) != 2
            || through < 1
            || through >= psibase::get_block_num(&tip)
        {
            return Err("Invalid anchor or delta boundary".into());
        }
        Self::empty(chain, tip, through)
    }

    fn empty(chain: Checksum256, tip: Checksum256, through: u32) -> Result<Self> {
        let shared = SharedDatabase::open(
            Path::new(""),
            &DatabaseConfig::with_sizes(32 << 20),
            OpenMode::Temporary,
        )
        .map_err(msg)?;
        let writer = shared.create_writer();
        let system = Rc::new(SystemContext::new(
            shared.clone(),
            WasmCache::new(128, None).map_err(msg)?,
        ));
        if !system.verifies_transaction_proofs() {
            return Err("Transaction proof checking is required".into());
        }
        *system.state_deltas.borrow_mut() = Some(Rc::new(
            StateDeltas::new(shared.share(), None).map_err(msg)?,
        ));
        let index = shared.clone();
        *system.index_threads.borrow_mut() = Some(Rc::new(IndexThreads::new(Spawn::Inline(
            Box::new(move |metered| {
                let cache = if metered {
                    WasmCache::metered(128, None)?
                } else {
                    WasmCache::new(128, None)?
                };
                Ok(SystemContext::new(index.clone(), cache))
            }),
        ))));
        let mut prev = BlockHeaderState::initial();
        prev.revision = Some(shared.get_head());
        prev.load_auth_state(&system, &writer).map_err(msg)?;
        Ok(Self {
            system,
            writer,
            prev,
            chain,
            tip,
            through,
            last_header: None,
            headers: VecDeque::new(),
            height: 1,
        })
    }

    // As in psinode/src/delta_sync.rs, authenticate the entire header path
    // before applying a delta. Keep only headers needed to name the requested prefix.
    fn header(&mut self, bytes: &[u8]) -> Result<Value> {
        if self.through == 1 || self.last_header == Some(self.tip) {
            return Err("Unexpected header".into());
        }
        let id = psibase::packed_header_block_id(bytes).map_err(msg)?;
        let h: BlockHeader = psibase::exact_pssz(bytes).map_err(msg)?;
        let parent = self.last_header.unwrap_or_else(|| {
            if self.height == 1 {
                self.chain
            } else {
                *self.prev.block_id()
            }
        });
        if h.previous != parent
            || psibase::get_block_num(&parent).checked_add(1) != Some(h.blockNum)
        {
            return Err("Broken header chain".into());
        }
        if h.blockNum >= psibase::get_block_num(&self.tip) && id != self.tip {
            return Err("Header path missed trusted head".into());
        }
        if self.height > 1 && h.blockNum == self.height + 1 {
            let reference = self
                .system
                .shared_database
                .get_delta_reference(&self.writer, &parent)
                .map_err(msg)?
                .ok_or("Missing checkpoint delta reference")?;
            if h.previousDelta != Some(reference) {
                return Err("Header disagrees with checkpoint delta".into());
            }
        }
        if h.blockNum > self.height + 1 && h.blockNum <= self.through + 1 {
            self.headers.push_back(h);
        }
        self.last_header = Some(id);
        Ok(json!(hex(&id)))
    }

    // Re-anchor an already checked local head. For a delta checkpoint the
    // committed successor is part of the local trust record, so even a new
    // external anchor must descend from it.
    fn retarget(&mut self, bytes: &[u8]) -> Result<Value> {
        if !matches!(bytes.len(), 36 | 68) || self.height < 2 || !self.headers.is_empty() {
            return Err("Invalid checkpoint boundary".into());
        }
        let tip = bytes[..32].try_into().unwrap();
        let through = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
        let last = psibase::get_block_num(&tip);
        if through < 1
            || through >= last
            || last < self.height
            || (last == self.height && self.prev.block_id() != &tip)
        {
            return Err("Checkpoint is newer or on a different branch".into());
        }
        self.last_header = None;
        if bytes.len() == 68 {
            let next = bytes[36..].try_into().unwrap();
            if psibase::get_block_num(&next) != self.height + 1
                || through < self.height
                || (self.height + 1 == last && next != tip)
            {
                return Err("Conflicting checkpoint successor".into());
            }
            self.last_header = Some(next);
        }
        self.tip = tip;
        self.through = through;
        Ok(json!({"height":self.height, "id":hex(self.prev.block_id())}))
    }

    fn apply(&mut self, bytes: &[u8], diagnostics: bool) -> Result<Value> {
        if self.last_header != Some(self.tip) {
            return Err("Unanchored header path".into());
        }
        let next = self.headers.pop_front().ok_or("No delta expected")?;
        let join =
            apply_block_delta(&self.system, &self.writer, bytes, &next, None).map_err(msg)?;
        self.height += 1;
        if join.head.header.blockNum != self.height || join.head.blockId != next.previous {
            return Err("Wrong delta head".into());
        }
        if self.headers.is_empty() {
            finish_join(&self.system, &self.writer, &join.head).map_err(msg)?;
            self.prev = BlockHeaderState::from_revision(
                join.head.clone(),
                &self.system,
                self.system.shared_database.get_head(),
            )
            .map_err(msg)?;
            self.prev
                .load_auth_state(&self.system, &self.writer)
                .map_err(msg)?;
        }
        if !diagnostics {
            return Ok(Value::Null);
        }
        self.row(
            join.head.blockId,
            bytes,
            json!({"kind":"delta","records":join.applied.records}),
        )
    }

    fn execute(&mut self, bytes: &[u8], diagnostics: bool, rebuild_delta: bool) -> Result<Value> {
        if (self.height < self.through) != rebuild_delta
            || self.height >= psibase::get_block_num(&self.tip)
        {
            return Err("Unexpected block".into());
        }
        let block: SignedBlock = psibase::exact_pssz(bytes).map_err(msg)?;
        let raw = psibase::packed_signed_block_block_bytes(bytes).map_err(msg)?;
        let id =
            psibase::packed_header_block_id(psibase::packed_block_header_bytes(raw).map_err(msg)?)
                .map_err(msg)?;
        let n = block.block.header.blockNum;
        if n != self.height + 1 || (n == 2 && id != self.chain) {
            return Err("Unexpected height or chain ID".into());
        }
        if n == psibase::get_block_num(&self.tip) && id != self.tip {
            return Err("Block missed trusted head".into());
        }
        let expected = if rebuild_delta {
            if self.last_header != Some(self.tip)
                || !self.system.verifies_transaction_proofs()
                || self.prev.block_num() != self.height
            {
                return Err("Cannot rebuild an unanchored or partial delta".into());
            }
            let next = self
                .headers
                .pop_front()
                .ok_or("No successor for missing delta")?;
            if next.previous != id || next.blockNum != n.checked_add(1).ok_or("Height overflow")? {
                return Err("Block differs from authenticated successor".into());
            }
            Some(next.previousDelta.ok_or("Missing successor commitment")?)
        } else {
            None
        };
        if !psibase::received_body_matches_header(&block.block, raw) {
            return Err("Invalid block body commitment".into());
        }
        let done = execute_block(&self.system, &self.writer, &self.prev, &block)
            .map_err(|e| msg(e.error))?;
        if *done.state.block_id() != id {
            return Err("Block ID or trusted head mismatch".into());
        }
        if done.traces.len() != block.block.transactions.len() {
            return Err("Missing transaction trace".into());
        }
        let trace_hash = |mut t: psibase::TransactionTrace| {
            for a in &mut t.action_traces {
                remove_time(a)
            }
            hex(&psibase::sha256(&psio::to_pssz(&t)))
        };
        let traces: Vec<_> = done.traces.into_iter().zip(&block.block.transactions).map(|(t,tx)|{
            json!({"id":hex(&psibase::packed_transaction_id(tx)), "hash":trace_hash(t)})
        }).collect();
        let proofs: Vec<_> = done.proof_traces.into_iter().map(trace_hash).collect();
        set_head_executed(
            &self.system,
            &self.writer,
            done.state.revision.clone().ok_or("Missing revision")?,
        )
        .map_err(msg)?;
        self.system
            .shared_database
            .remove_revisions(&self.writer, &id)
            .map_err(msg)?;
        self.prev = done.state;
        self.height = n;
        let deltas = self.system.state_deltas.borrow();
        let delta = deltas.as_ref().unwrap().take_bytes(&id).map_err(msg)?;
        if let Some(expected) = expected {
            if psinode_native::state_delta::reference(&delta) != expected {
                return Err("Rebuilt delta differs from signed commitment".into());
            }
        }
        // Taking the delta above also drains the native delta queue. During
        // long catch-up, skip only the expensive UI digest of every state row.
        if !diagnostics {
            return Ok(Value::Null);
        }
        self.row(
            id,
            &delta,
            json!({"kind":"executed","claimsChecked":self.system.verifies_transaction_proofs(),"traces":traces,"proofTraces":proofs,"signatureBytes":block.signature.len()}),
        )
    }

    fn row(&self, id: Checksum256, delta: &[u8], row: Value) -> Result<Value> {
        let mut row = self.digest(id, row)?;
        row["deltaHash"] = json!(hex(&psibase::sha256(delta)));
        row["deltaId"] = json!(hex(&psinode_native::state_delta::reference(delta).id));
        row["deltaSize"] = json!(delta.len());
        Ok(row)
    }

    fn digest(&self, id: Checksum256, mut row: Value) -> Result<Value> {
        let _scan = Scan::begin();
        let sum = build_state_checksum(&self.system, &self.system.shared_database.get_head())
            .map_err(msg)?;
        let db = psinode_native::db::Database::new(
            self.system.shared_database.clone(),
            self.system.shared_database.get_head(),
        );
        let _read = db.start_read().map_err(msg)?;
        // The diagnostic digest is the exact PSSZ list of rows. Native
        // table order (0, 1) and each cursor's key order already match the
        // wire order. Size the offset table on one walk, then hash record
        // encodings on the next. No state-sized row vector or packed copy.
        use sha2::{Digest, Sha256};
        type Row = (u32, Vec<u8>, Vec<u8>);
        const WIDTH: usize = <Vec<Row> as psio::pssz::PsszPack<psio::Pssz>>::OFFSET_WIDTH;
        const _: () = assert!(WIDTH == 4);
        let walk = |visit: &mut dyn FnMut(Row) -> Result<()>| -> Result<()> {
            for table in [psibase::DbId::Native, psibase::DbId::Service] {
                let tag =
                    psinode_native::state_delta::number_of(table).ok_or("Missing delta table")?;
                let mut key = Vec::new();
                while let Some(record) = db.kv_greater_equal_raw(table, &key, 0).map_err(msg)? {
                    key.clone_from(&record.key);
                    key.push(0);
                    visit((tag, record.key, record.value))?;
                }
            }
            Ok(())
        };
        let mut lengths = Vec::new();
        walk(&mut |entry| {
            lengths.push(
                u32::try_from(<Row as psio::pssz::PsszPack<psio::Pssz>>::pssz_size(&entry))
                    .map_err(msg)?,
            );
            Ok(())
        })?;
        row["rowCount"] = json!(lengths.len());
        let mut hash = Sha256::new();
        let mut offset = u32::try_from(lengths.len() * WIDTH).map_err(msg)?;
        for size in lengths {
            hash.update(offset.to_le_bytes());
            offset = offset
                .checked_add(size)
                .ok_or("Row diagnostic size overflow")?;
        }
        walk(&mut |entry| {
            hash.update(psio::to_pssz(&entry));
            Ok(())
        })?;
        row["rowHash"] = json!(hex(&hash.finalize()));
        row["number"] = json!(self.height);
        row["id"] = json!(hex(&id));
        row["serviceRoot"] = json!(hex(&sum.serviceRoot));
        row["nativeRoot"] = json!(hex(&sum.nativeRoot));
        if let Some(roots) = sum.eventsRoots {
            row["eventsHash"] = json!(hex(&psibase::sha256(&psio::to_pssz(&roots))))
        }
        Ok(row)
    }

    fn finish(&self, delta_only: bool) -> Result<Value> {
        if delta_only {
            if self.height != self.through
                || self.height + 1 != psibase::get_block_num(&self.tip)
                || self.last_header != Some(self.tip)
                || !self.headers.is_empty()
            {
                return Err("Incomplete delta sync".into());
            }
        } else if self.prev.block_id() != &self.tip
            || self.height != psibase::get_block_num(&self.tip)
        {
            return Err("Incomplete replay".into());
        }
        Ok(json!({"height":self.height,"id":hex(self.prev.block_id()),"anchor":hex(&self.tip)}))
    }
}

fn remove_time(a: &mut psibase::ActionTrace) {
    a.total_time = Default::default();
    for child in &mut a.inner_traces {
        if let psibase::InnerTraceEnum::ActionTrace(t) = &mut child.inner {
            remove_time(t)
        }
    }
}

// Large diagnostic walks and export must not evict the validator's hot set.
struct Scan;
impl Scan {
    fn begin() -> Self {
        pager::scanning(true);
        Self
    }
}
impl Drop for Scan {
    fn drop(&mut self) {
        pager::scanning(false);
    }
}

fn cache_report(flush: bool) -> Result<Value> {
    let s = pager::stats(flush)?;
    Ok(json!({
        "pageBytes":s.page_bytes,"cacheBytes":s.cache_bytes,
        "peakResidentBytes":s.peak_resident_bytes,"hits":s.hits,"misses":s.misses,
        "evictions":s.evictions,"promotions":s.promotions,"protectedHits":s.protected_hits,
        "scanMisses":s.scan_misses,"liveBytes":s.live_bytes,"peakLiveBytes":s.peak_live_bytes,
        "objects":s.objects,"peakObjects":s.peak_objects,"fileBytes":s.file_bytes,
        "reads":s.reads,"writes":s.writes,"readBytes":s.read_bytes,"writeBytes":s.write_bytes,
        "flushes":s.flushes
    }))
}

#[derive(Default)]
struct Session {
    input: Vec<u8>,
    output: Vec<u8>,
    replay: Option<Replay>,
    fork: Option<sandbox::Fork>,
    leaf_cache: Option<psinode_native::db::ConstRevisionPtr>,
    verifier: Option<finality::Verifier>,
    bootstrap: Option<merged::Bootstrap>,
    export: Option<state::Export>,
    restore: Option<state::Import>,
}
thread_local! { static SESSION:RefCell<Session>=RefCell::new(Session::default()); }

impl Session {
    // Return precisely the authenticated header bytes used by the delta
    // protocol. Do not re-encode extensions or forward unverified auth code.
    fn signed_header(&mut self) -> Result<Vec<u8>> {
        self.verifier
            .as_mut()
            .ok_or("No header verifier")?
            .push(&self.input)?;
        let header = psibase::packed_signed_block_header_bytes(&self.input).map_err(msg)?;
        Ok(psibase::header_without_auth_code(header)
            .map_err(msg)?
            .into_owned())
    }
    fn call(&mut self, op: u32) -> Result<Value> {
        if op == 40 || op == 41 {
            if self.replay.is_some()
                || self.verifier.is_some()
                || self.bootstrap.is_some()
                || self.restore.is_some()
                || self.export.is_some()
            {
                return Err("Open a persistent database in a fresh validator".into());
            }
            let (r, info) = durable::open(&std::mem::take(&mut self.input), op == 41)?;
            self.replay = Some(r);
            return Ok(info);
        }
        if op == 35 {
            if self.input.len() != 8
                || self.replay.is_some()
                || self.bootstrap.is_some()
                || self.verifier.is_some()
            {
                return Err("Configure storage before starting the validator".into());
            }
            let page = u32::from_le_bytes(self.input[..4].try_into().unwrap());
            let cache = u32::from_le_bytes(self.input[4..].try_into().unwrap());
            pager::enable(page as usize, cache as usize)?;
            return cache_report(false);
        }
        if op == 36 || op == 37 {
            return cache_report(op == 37);
        }

        if let Some(export) = &self.export {
            if op != 31 {
                return Err("Snapshot export in progress".into());
            }
            if let Some(hash) = export.digest() {
                self.export = None;
                return Ok(json!(hex(&hash)));
            }
            return Ok(Value::Null);
        }
        if let Some(restore) = &mut self.restore {
            match op {
                33 => restore.push(&self.input)?,
                34 => {
                    self.restore
                        .take()
                        .unwrap()
                        .finish(self.replay.as_mut().unwrap())?;
                    self.input = Vec::new();
                }
                _ => return Err("Checkpoint recovery in progress".into()),
            }
            return Ok(Value::Null);
        }
        // No signed history, saved state, or existing store can be
        // replaced by a remote set. Only an empty live session can join.
        if op == 22 {
            if self.replay.is_some() || self.verifier.is_some() || self.bootstrap.is_some() {
                return Err("A merged set requires a fresh session".into());
            }
            let bootstrap = merged::Bootstrap::begin(&self.input)?;
            let info = bootstrap.info();
            self.bootstrap = Some(bootstrap);
            return Ok(info);
        }
        if op == 18 {
            if self.bootstrap.take().is_some() {
                self.replay = None;
                self.verifier = None;
            } else {
                self.verifier.take().ok_or("No header verifier")?;
            }
            return Ok(Value::Null);
        }
        if let Some(bootstrap) = &mut self.bootstrap {
            match op {
                23 if self.replay.is_none() => {
                    bootstrap.successor(&self.input)?;
                    return Ok(Value::Null);
                }
                24 if self.replay.is_none() => {
                    bootstrap.open(&self.input)?;
                    return Ok(Value::Null);
                }
                25 | 26 if self.replay.is_none() => {
                    bootstrap.chunk(&self.input, op == 26)?;
                    return Ok(Value::Null);
                }
                27 if self.replay.is_none() && self.input.is_empty() => {
                    let loaded = bootstrap.finish()?;
                    self.input = Vec::new();
                    let Some((replay, verifier, files)) = loaded else {
                        self.bootstrap = None;
                        return Ok(json!({"older":true}));
                    };
                    self.replay = Some(replay);
                    self.verifier = Some(verifier);
                    return Ok(json!({"files":files}));
                }
                12 | 17 if self.verifier.is_some() => {}
                _ => return Err("Unconfirmed delta set".into()),
            }
        }
        // A new instance defaults to full validation. Only an explicit
        // transition-only start may take the producers' word for claims.
        if (op == 0 || op == 14) && self.replay.is_none() {
            let replay = Replay::new(&self.input)?;
            if op == 14 {
                if replay.through != 1 {
                    return Err("Transition replay requires signed blocks".into());
                }
                replay.system.trust_producers_for_transaction_proofs();
            }
            self.replay = Some(replay);
            return Ok(Value::Null);
        }
        if op == 13 {
            return finality::inspect(&self.input);
        }
        // 10 audits every detached signature. 21 authenticates linked
        // ranges, checking all changes and the final commitment of each range.
        if op == 10 || op == 21 {
            if self.input.len() != 96 || self.verifier.is_some() {
                return Err("Expected genesis, policy and finalized anchor".into());
            }
            let chain = self.input[..32].try_into().unwrap();
            let policy = self.input[32..64].try_into().unwrap();
            let anchor = self.input[64..].try_into().unwrap();
            let mut verifier = match &self.replay {
                None if chain == anchor => finality::Verifier::new(chain, policy)?,
                Some(r) if chain == r.chain => finality::Verifier::resume(r, policy, anchor)?,
                _ => return Err("Unexpected chain or anchor".into()),
            };
            if op == 21 {
                verifier.authenticate_ranges();
            }
            self.verifier = Some(verifier);
            return Ok(Value::Null);
        }
        if op == 17 {
            return Ok(json!(self
                .verifier
                .as_mut()
                .ok_or("No header verifier")?
                .advanced()?));
        }
        if op == 12 {
            let result = self.verifier.take().ok_or("No header verifier")?.finish()?;
            self.bootstrap = None;
            return Ok(result);
        }
        let r = self.replay.as_mut().ok_or("Start replay first")?;
        match op {
            29 if self.verifier.is_none() => {
                self.input = Vec::new();
                self.export = Some(state::Export::new(r)?);
                Ok(Value::Null)
            }
            32 if self.verifier.is_none() => {
                self.restore = Some(state::Import::new(
                    r,
                    self.input.as_slice().try_into().map_err(msg)?,
                )?);
                Ok(Value::Null)
            }
            1 => r.header(&self.input),
            2 | 15 => r.apply(&self.input, op == 2),
            3 | 16 => r.execute(&self.input, op == 3, false),
            19 | 20 => r.execute(&self.input, op == 19, true),
            4 | 5 => r.finish(op == 5),
            7 => {
                if self.input.len() <= 32 {
                    return Err("Empty checkpoint".into());
                }
                let digest = self.input[..32].try_into().unwrap();
                state::restore(r, &self.input[32..], &digest)?;
                self.input = Vec::new();
                Ok(Value::Null)
            }
            38 if self.verifier.is_none() && r.height > 1 => {
                r.finish(r.through == r.height)?;
                r.digest(*r.prev.block_id(), json!({}))
            }
            8 => r.retarget(&self.input),
            _ => Err("Invalid operation".into()),
        }
    }
}

#[no_mangle]
pub extern "C" fn reserve(n: usize) -> *mut u8 {
    SESSION.with_borrow_mut(|s| {
        s.input.resize(n, 0);
        s.input.as_mut_ptr()
    })
}

#[no_mangle]
pub extern "C" fn step(op: u32) -> usize {
    SESSION.with_borrow_mut(|s| {
        // Snapshot payloads bypass the JSON path. Zero is never a valid
        // snapshot, and tells the caller to read the JSON error via step(9).
        if op == 9 {
            return s.output.len();
        }
        // Read-only requests use a completed revision. A rejected browser
        // request cannot reset a verified head or a separate in-flight sync.
        if s.fork.is_some() && !matches!(op, 36 | 37 | 43..=50) {
            s.output = br#"{"error":"Cannot sync or seal a private test fork"}"#.to_vec();
            return if matches!(op, 6 | 11 | 30 | 39 | 42) {
                0
            } else {
                s.output.len()
            };
        }
        if matches!(op, 43..=50) {
            let result = pager::check().and_then(|()| {
                if s.verifier.is_some()
                    || s.bootstrap.is_some()
                    || s.restore.is_some()
                    || s.export.is_some()
                {
                    return Err("Wait for the verified head".to_string());
                }
                let r = s.replay.as_ref().ok_or("Start replay first")?;
                r.finish(r.through == r.height)?;
                match op {
                    43 => query::serve(r, s.fork.as_ref(), s.leaf_cache.as_ref(), &s.input),
                    50 => s
                        .fork
                        .as_ref()
                        .ok_or("No private fork".to_owned())?
                        .events_for(&s.input),
                    49 => {
                        let head = s.fork.as_ref().map(|f| &f.head).or(s.leaf_cache.as_ref());
                        let (revision, reply) = query::mount_chunk(r, head, &s.input)?;
                        if let Some(f) = &mut s.fork {
                            f.head = revision;
                        } else {
                            s.leaf_cache = Some(revision);
                        }
                        Ok(reply)
                    }
                    48 => s
                        .fork
                        .as_ref()
                        .ok_or("No private fork".to_string())?
                        .roots(r),
                    45 | 46 | 47 => {
                        if (op == 46) != s.fork.is_none() {
                            return Err("Wrong sandbox phase".into());
                        }
                        let (new, reply) =
                            sandbox::advance(r, s.fork.as_ref(), &s.input, op == 47)?;
                        pager::check()?;
                        s.leaf_cache = None;
                        s.fork = Some(new);
                        serde_json::to_vec(&reply).map_err(msg)
                    }
                    _ => assets::catalog(r, s.fork.as_ref(), &s.input)
                        .map(|v| serde_json::to_vec(&v).unwrap()),
                }
            });
            s.input = Vec::new();
            match pager::check().and(result) {
                Ok(data) => s.output = data,
                Err(error) => {
                    s.output = serde_json::to_vec(&json!({"error":error})).unwrap();
                    if op == 43 {
                        return 0;
                    }
                }
            }
            return s.output.len();
        }
        // The local overlay belongs to this revision alone. A fresh
        // verified sync will fault in the new head's leaves on demand.
        if !matches!(op, 36 | 37 | 38) {
            s.leaf_cache = None;
        }
        if matches!(op, 6 | 11 | 30 | 39 | 42) {
            let _scan = (op == 30 || op == 6).then(Scan::begin);
            let result = if op == 30 {
                match (&mut s.export, &s.replay) {
                    (Some(cursor), Some(replay)) => cursor.next(replay),
                    _ => Err("Snapshot export not started".into()),
                }
            } else if s.export.is_some() || s.restore.is_some() {
                Err("Checkpoint operation in progress".into())
            } else if op == 39 || op == 42 {
                if s.verifier.is_some() || s.bootstrap.is_some() || s.replay.is_none() {
                    Err("Unconfirmed persistent head".into())
                } else if op == 39 {
                    durable::seal(s.replay.as_ref().unwrap())
                } else {
                    pager::live_pages()
                }
            } else if op == 11 {
                s.signed_header()
            } else if s.bootstrap.is_some() {
                Err("Unconfirmed delta set".into())
            } else {
                s.input = Vec::new();
                s.replay
                    .as_ref()
                    .ok_or_else(|| "Start replay first".to_string())
                    .and_then(state::export)
            };
            match pager::check().and(result) {
                Ok(data) => {
                    s.output = data;
                    return s.output.len();
                }
                Err(error) => {
                    s.output = serde_json::to_vec(&json!({"error":error})).unwrap();
                    s.replay = None;
                    s.verifier = None;
                    s.bootstrap = None;
                    s.export = None;
                    s.restore = None;
                    return 0;
                }
            }
        }
        s.output = Vec::new();
        let result = pager::check().and_then(|()| s.call(op));
        let result = pager::check().and(result);
        if result.is_err() {
            s.verifier = None;
            s.bootstrap = None;
            s.export = None;
            s.restore = None;
            s.replay = None;
        }
        let value = result.unwrap_or_else(|error| json!({"error":error}));
        s.output = serde_json::to_vec(&value).unwrap();
        s.output.len()
    })
}

#[no_mangle]
pub extern "C" fn result() -> *const u8 {
    SESSION.with_borrow(|s| s.output.as_ptr())
}
