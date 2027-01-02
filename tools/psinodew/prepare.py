#!/usr/bin/env python3
"""Stage the pinned node without modifying the checkout or its workspace."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
PIN = '98681bcbfc4cbb61b99ff28336bab624145cb9f1'
source, out = (Path(p).resolve() for p in sys.argv[1:])
PSIO = '1bfcab53b6790cb61852403293948770614ce07d'
native = out / 'psinode-native/src'
out.mkdir(exist_ok=True, parents=True)
marker = out / '.psinodew'
if any(out.iterdir()) and (not marker.is_file() or marker.read_text() != PIN):
    sys.exit('Use a new, empty staging directory')
marker.write_text(PIN)

def snapshot(repo, commit, target):
    # Read immutable objects only. Ignore checkout edits, including untracked modules.
    target.mkdir(parents=True, exist_ok=True)
    with subprocess.Popen(['git','-C',repo,'archive',commit],stdout=subprocess.PIPE) as archive:
        subprocess.run(['tar','-x','-C',target,'-f','-'],stdin=archive.stdout,check=True)
        if archive.wait():
            sys.exit(f"Cannot read {commit} from {repo}")

psio = os.environ.get('PSIO_SOURCE', source/'external/psio')
if (out/'pin').exists():
    shutil.rmtree(out/'pin')
snapshot(source,PIN,out/'pin')
source = out/'pin'
snapshot(psio,PSIO,source/'external/psio')
node = source/'rust/node'
for name in ['psinode-native', 'psinode-storage', 'psizam', 'psinodew', 'psinode-vault']:
    if (out / name).exists():
        shutil.rmtree(out / name)
    (out / name / 'src').mkdir(parents=True)

def write(path, text):
    (out / path).write_text(text)

def manifest(name, deps='', features=''):
    write(name + '/Cargo.toml', f'''[package]
name="{name}"
version="0.29.0"
edition="2021"
{features}
[dependencies]
{deps}
''')

def disk(path):
    return '{ path = ' + json.dumps(str(source / path)) + ' }'

base = f'''psibase = {disk('rust/psibase')}
psio = {disk('external/psio/rust/psio')}
serde_json = "1.0"
'''
write('Cargo.toml','''[workspace]
members = ["psinodew"]
exclude = ["pin"]
resolver = "2"
[profile.release]
opt-level = 2
panic = "abort"
strip = "debuginfo"
''')
lock = HERE / 'Cargo.lock'
shutil.copyfile(lock, out/'Cargo.lock')
manifest('psinodew', base + 'sha2="0.11"\npsinode-native={path="../psinode-native"}\npsinode-storage={path="../psinode-storage"}', '[lib]\ncrate-type=["cdylib"]')
shutil.copytree(HERE / 'src', out / 'psinodew/src', dirs_exist_ok=True)
subprocess.run([sys.executable,HERE/"extract_bft.py",source,out/"psinodew/src"], check=True)
subprocess.run([sys.executable,HERE/"extract_proof.py",source,out/"psinodew/src"], check=True)
# The node's own plan for a reply that names rows (a stored file of more
# than one chunk), unchanged. query.rs sends those rows with it.
shutil.copyfile(node/'psinode-http/src/rows.rs', out/'psinodew/src/native_rows.rs')
manifest('psizam', '', '[features]\ndefault=[]\nengine=[]\ntesting=[]')
for path in ['lib.rs','admission']:
    src = node / 'psizam/src' / path
    dest = out / 'psizam/src' / path
    (shutil.copytree if src.is_dir() else shutil.copyfile)(src, dest)
manifest('psinode-native', base + '''psinode-storage = {path="../psinode-storage"}
psinode-vault = {path="../psinode-vault"}
psizam = {path="../psizam", features=["engine"]}
sha2_11 = {package="sha2",version="0.11"}
log="0.4"
libc="0.2"''','''[features]
embedding=[]
consensus-mutations=[]
test-faults=[]
testing=[]''')
shutil.copytree(node / 'psinode-native/src', native, dirs_exist_ok=True)
manifest('psinode-vault')
shutil.copyfile(HERE / 'portable/vault.rs',out/'psinode-vault/src/lib.rs')
for name in ['storage', 'engine']:
    adapter = HERE / name / 'prepare.py'
    subprocess.run([sys.executable, adapter, source, out],check=True)
def patch(name, old, new):
    path = native / name
    text = path.read_text()
    if text.count(old) != 1:
        sys.exit(f"Unexpected source in {path} for {old[:50]}")
    path.write_text(text.replace(old, new))

shutil.copyfile(HERE/'portable/mount.rs', native/'mount.rs')
patch('file_store.rs','use std::os::unix::fs::{FileExt, OpenOptionsExt};','use crate::platform::FileExt;')
patch('file_store.rs','.mode(0o644)','')
patch('health/ring.rs','use std::os::unix::fs::FileExt;', 'use crate::platform::FileExt;')
delta_file = (native/'state_delta_set.rs').read_text()
patch('state_delta_set.rs',delta_file[delta_file.index('pub struct Mapped {'):delta_file.index('/// An input of a merge:')],'''pub enum Mapped {}
impl Mapped {
    pub fn open(_: &Path) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
impl AsRef<[u8]> for Mapped { fn as_ref(&self) -> &[u8] { match *self {} } }

''')
for path in native.rglob('*.rs'):
    text = path.read_text()
    if 'Instant' in text or 'SystemTime::now' in text:
        text = text.replace('std::time::Instant','crate::platform::time::Instant')
        text = text.replace('std::time::{Duration, Instant','crate::platform::time::{Duration, Instant')
        text = text.replace('std::time::SystemTime::now()', 'crate::platform::time::wall()')
        text = text.replace('SystemTime::now()', 'crate::platform::time::wall()')
        path.write_text(text)
shutil.copyfile(HERE/'portable/platform.rs',native/'platform.rs')
with (native/'lib.rs').open('a') as f:
    f.write('\npub mod platform;\n')

# Drain completed logs inline at the same barrier where native waits for a worker.
# Keep the node's write log, make(), reference checks and apply unchanged.
delta = 'state_deltas.rs'
s = (native/delta).read_text()
patch(delta, '    thread: Option<std::thread::JoinHandle<()>>,', '''    database: crate::db::SharedDatabase,
    queue: Receiver<Job>,''')
patch(delta, s[s.index('        let thread_directory ='):s.index('        Ok(StateDeltas {')],'''        if directory.is_some() { return Err(Error::msg("in-memory delta storage only")); }
        let stopping = Arc::new(AtomicBool::new(false));
''')
patch(delta,'            thread: Some(thread),','            database: database.attach()?, queue,')
patch(delta,'''        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }''','')
patch(delta,'        let mut made = slot.made.lock().unwrap_or_else(|e| e.into_inner());','''        for job in self.queue.try_iter() {
            let target = job.slot.clone();
            match make(&self.database, job, &self.stopping) {
                Ok(Some((made, bytes, _))) => publish(&target, Ok((made, Some(Arc::new(bytes))))),
                Ok(None) => {},
                Err(e) => publish(&target, Err(e.to_string())),
            }
        }
        let made = slot.made.lock().unwrap_or_else(|e| e.into_inner());''')
patch(delta,'            made = slot.ready.wait(made).unwrap_or_else(|e| e.into_inner());','            return Err(Error::msg("delta log not closed"));')
patch(delta, s[s.index('fn next_of<T>'):s.index('fn publish(slot:')],'''fn next_of<T>(channel: &Receiver<T>, _: &AtomicBool) -> Option<T> {
    channel.try_recv().ok()
}

''')
write('psinodew/build.rs','''fn main(){
    println!("cargo:rustc-link-arg=-zstack-size=16777216");
    println!("cargo:rustc-link-arg=--max-memory=1073741824");
}
''')

patch(delta,'Receiver, RecvTimeoutError, Sender','Receiver, Sender')
patch(delta,'    pub fn bytes(&self, block_id: &Checksum256) -> Result<Option<Vec<u8>>> {','''    pub fn take_bytes(&self, block_id: &Checksum256) -> Result<Arc<Vec<u8>>> {
        self.settle(block_id, true)?;
        self.shared.memory.borrow_mut().remove(block_id).ok_or_else(|| Error::msg("missing sealed delta"))
    }

    pub fn bytes(&self, block_id: &Checksum256) -> Result<Option<Vec<u8>>> {''')

subprocess.run([sys.executable, HERE/"portable/stream.py", native], check=True)
with (native/'db.rs').open('a') as f:
    f.write('''
impl SharedDatabase {
    pub fn durable_roots(&self) -> std::result::Result<Vec<u8>, String> {
        self.imp.trie.encode_roots()
    }
}
''')

# Dedicated browser RPC contexts run against the verified head. The only
# node-local function they supply is x-http.rootHost for the chain's http
# service. The normal dispatcher and guest code remain in use everywhere
# else. Full replay, consensus and signature checks have no such hook.
tc = "transaction_context.rs"
patch(tc, "pub struct TransactionContext {", """pub struct TransactionContext {
    browser_rpc: Cell<bool>,
    browser_missing: Cell<Option<[u8; 32]>>,""")
patch(tc, "            this: this.clone(),", """            browser_rpc: Cell::new(false),
            browser_missing: Cell::new(None),
            this: this.clone(),""")
patch(tc, "    /// A service calls a service. The trace comes back whether or not the", """    pub(crate) fn browser_miss(&self, db: psibase::DbId, key: &[u8]) {
        if self.browser_rpc.get() && db == psibase::DbId::WriteOnly && self.browser_missing.get().is_none() {
            self.browser_missing.set(psibase::files_format::stored_chunk::hash_of_data_key(
                psibase::account!("ipfs").value, key));
        }
    }

    pub fn browser_read(&self, action: Action) -> Result<Vec<u8>> {
        let mode = self.db_mode.get();
        check(mode.is_subjective && !mode.is_sync && !mode.sockets, "Not a browser query")?;
        self.browser_rpc.set(true);
        let result = self.exec_non_trx_action(0, action);
        self.browser_rpc.set(false);
        // No side effects of the temporary request are published.
        self.set_failed();
        if let Some(hash) = self.browser_missing.take() {
            return Err(Error::msg(format!("Missing verified chunk {}", psibase::files_format::Cid::raw(hash))));
        }
        result?;
        self.take_trace().action_traces.pop()
            .map(|a| a.raw_retval).ok_or_else(|| Error::msg("Missing query response"))
    }

    /// A service calls a service. The trace comes back whether or not the""")
patch(tc, "        // A CALL BY VERIFY CODE NAMES ITS CALLEE BY HASH (claims-build.md,",
    """        if self.browser_rpc.get()
            && action.sender == psibase::account!("http")
            && action.service == psibase::account!("x-http")
            && action.method == MethodNumber::from_name("rootHost")
        {
            let mut ac = ActionContext::new(db, action, self.tracing);
            ac.action_trace.raw_retval = psio::to_pssz(&"localhost".to_string());
            return (ac.finish(db), Ok(()));
        }
        // A CALL BY VERIFY CODE NAMES ITS CALLEE BY HASH (claims-build.md,""")

# Report the exact absent leaf, even for multi-chunk files. Only the
# read-only browser dispatcher records a fault. Never choose a network
# location on behalf of a guest or consume its error string as a URI.
patch("native_functions.rs", """            tc.block_context
                .db
                .kv_get_raw(bucket.db, &full_key)?
                .filter(|value| !erased_failed_event(&tc, bucket.db, &full_key, value))""",
    """            let value = tc.block_context.db.kv_get_raw(bucket.db, &full_key)?;
            if value.is_none() { tc.browser_miss(bucket.db, &full_key); }
            value.filter(|value| !erased_failed_event(&tc, bucket.db, &full_key, value))""")
# The private branch consumes its events directly without a socket hub.
patch("block_context.rs", "|| (self.keep_ui_events.get() && self.system_context.ui_events.borrow().is_some())",
    "|| self.keep_ui_events.get()")

# A service asks the node for random bytes (`getRandom`), and the node asks
# the operating system, which a page does not have. Whoever embeds this code
# names a source once (`RANDOM`): the tester does (tester/lib.rs). The
# browser node names none, so the call is refused there, as it was while the
# node read a file that a page does not have.
patch("native_functions.rs", '''    use rand_core::RngCore;
    rand_core::OsRng
        .try_fill_bytes(dest)
        .map_err(|e| Error::caused(Cause::Node, format!("getRandom: {e}")))
''', '''    match RANDOM.get() {
        Some(fill) => Ok(fill(dest)),
        None => Err(Error::caused(Cause::Node, "getRandom: no source of randomness was named")),
    }
''')
with (native/'native_functions.rs').open('a') as f:
    f.write('\npub static RANDOM: std::sync::OnceLock<fn(&mut [u8])> = std::sync::OnceLock::new();\n')
