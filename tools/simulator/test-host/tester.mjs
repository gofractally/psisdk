// Rust tester import adapter. Bind only to disposable chain instances. Never
// share the guest's pointers, WebAssembly.Memory, or imports with a service.
const empty = new Uint8Array();
const decode = new TextDecoder();
const limit = 8 << 20;
const reject = (operation) => {
  throw Error("Unsupported chain test operation: " + operation);
};
function range(memory, pointer, size) {
  const p = pointer >>> 0,
    n = size >>> 0;
  if (n > limit || p + n > memory.buffer.byteLength)
    throw Error("Invalid test buffer");
  return new Uint8Array(memory.buffer, p, n);
}

function simulator(host) {
  let x;
  const sys = {
    fd_prestat_get: () => 8,
    fd_prestat_dir_name: () => 8,
    fd_write: () => 8,
    environ_get: () => 0,
    environ_sizes_get(a, b) {
      const v = new DataView(x.memory.buffer);
      v.setUint32(a >>> 0, 0, true);
      v.setUint32(b >>> 0, 0, true);
      return 0;
    },
    random_get(p, n) {
      crypto.getRandomValues(range(x.memory, p, n));
      return 0;
    },
    proc_exit(code) {
      throw Error("Simulator terminated with code " + code);
    },
  };
  x = new WebAssembly.Instance(host, { wasi_snapshot_preview1: sys }).exports;
  return (op, data = empty, arg = 0, extra = 0) => {
    if (!(data instanceof Uint8Array) || data.length > limit)
      throw Error("Invalid simulator input");
    const p = x.tester_input(data.length);
    if (!p) throw Error("Simulator input exceeds limit");
    range(x.memory, p, data.length).set(data);
    const reply = x.tester_call(op, arg, extra);
    const result = range(
      x.memory,
      Number(reply & 0xffffffffn),
      Number(reply >> 32n),
    ).slice();
    if (result[0] === 1) throw Error(decode.decode(result.subarray(1)));
    if (result[0] === 2) return null;
    if (result[0] === 3) {
      const n = new DataView(result.buffer).getUint32(1, true);
      if (n > result.length - 5) throw Error("Invalid simulator key");
      return { key: result.subarray(5, 5 + n), data: result.subarray(5 + n) };
    }
    if (result[0] !== 0) throw Error("Invalid simulator response");
    return { key: empty, data: result.subarray(1) };
  };
}

export function createTester({
  host,
  service,
  query = empty,
  account,
  guest,
  memory = () => guest().memory,
}) {
  const stats = {
    chains: 0,
    blocks: 0,
    transactions: 0,
    queries: 0,
    reads: 0,
    takeEvents: 0,
  };
  const read = (p, n) => range(memory(), p, n);
  const chain = (id) => {
    if (!current || id !== current.id) throw Error("Invalid test chain handle");
    return current;
  };
  let current,
    value = empty,
    key = empty,
    nextSocket = 1;
  const sockets = new Map();
  const save = (result) => {
    key = result?.key ?? empty;
    value = result?.data ?? empty;
    return result ? value.length : -1;
  };
  function kv(op, id, db, p, n, prefix = 0) {
    stats.reads++;
    return save(chain(id).call(op, read(p, n), db, prefix));
  }
  const psibase = {
    createChain() {
      if (current) reject("multiple simultaneous chains");
      if (!host || !service || !account)
        throw Error("Chain test requires compiled host, service and account");
      const call = simulator(host);
      call(0, service);
      call(1, query);
      call(2, new TextEncoder().encode(account));
      current = { id: ++stats.chains, call };
      return current.id;
    },
    destroyChain(id) {
      chain(id);
      current = undefined;
      sockets.clear();
      save(null);
    },
    startBlock(id, time) {
      chain(id).call(3, empty, time);
      stats.blocks++;
    },
    finishBlock(id) {
      chain(id).call(4);
    },
    pushTransaction(id, p, n) {
      stats.transactions++;
      return save(chain(id).call(5, read(p, n)));
    },
    takeEvents(id) {
      stats.takeEvents++;
      return save(chain(id).call(6));
    },
    runAction(id, mode, head, p, n) {
      return save(chain(id).call(8, read(p, n), mode, head));
    },
    getResult(p, n, offset) {
      const start = offset >>> 0;
      read(p, n).set(value.subarray(start, start + (n >>> 0)));
      return value.length;
    },
    getKey(p, n) {
      read(p, n).set(key.subarray(0, n >>> 0));
      return key.length;
    },
    kvGet(id, db, p, n) {
      return kv(9, id, db, p, n);
    },
    kvGreaterEqual(id, db, p, n, prefix) {
      return kv(10, id, db, p, n, prefix);
    },
    kvLessThan(id, db, p, n, prefix) {
      return kv(11, id, db, p, n, prefix);
    },
    kvMax(id, db, p, n) {
      return kv(12, id, db, p, n, n);
    },
    // Chain::new writes its host config to the node-local session before
    // startSession. There is no node in this host. Only this handshake exists.
    checkoutSubjective(id) {
      const c = chain(id);
      if (c.started || c.session) reject("subjective state");
      c.session = true;
    },
    kvPut(id, db, p, n, v, m) {
      const c = chain(id);
      if (!c.session || db !== 67 || c.config) reject("database writes");
      const prefix = read(p, n),
        data = read(v, m);
      if (prefix.length + data.length > 4096) reject("tester configuration");
      const config = new Uint8Array(prefix.length + data.length);
      config.set(prefix);
      config.set(data, prefix.length);
      c.call(13, config, db, prefix.length);
      c.config = true;
    },
    commitSubjective(id) {
      const c = chain(id);
      if (!c.session || !c.config) reject("subjective commit");
      c.started = true;
      c.session = false;
      return 1;
    },
    kvRemove() {
      reject("database writes");
    },
    httpRequest(id, p, n) {
      if (sockets.size >= 4) reject("pending HTTP request limit");
      const fd = nextSocket++;
      sockets.set(fd, chain(id).call(7, read(p, n)));
      stats.queries++;
      return fd;
    },
    socketRecv(fd, out) {
      if (!sockets.has(fd)) return 8;
      const size = save(sockets.get(fd));
      sockets.delete(fd);
      new DataView(memory().buffer).setUint32(out >>> 0, size, true);
      return 0;
    },
    abortMessage(p, n) {
      throw Error(decode.decode(read(p, n)));
    },
  };
  // wasm-ld imports env.* for the test crate but the linked crate already
  // exports the Rust polyfills, which dispatch to its selected tester handle.
  const env = Object.create(null);
  for (const name of [
    "kvOpen",
    "psibase_proxy_kv_open",
    "kvOpenAt",
    "kvGet",
    "kvScan",
    "kvClose",
    "kvPut",
    "kvRemove",
    "kvRemoveRange",
    "getResult",
    "abortMessage",
  ]) {
    env[name] = (...args) => guest()[name](...args);
  }
  const psiserve_process = {
    spawn: () => reject("spawn"),
    poll: () => reject("poll"),
    wait: () => reject("wait"),
  };
  return { psibase, env, psiserve_process, stats };
}

// Instantiate a WASI reactor without granting access to a real environment,
// sockets, processes, or directories. Rust panics write to stderr before the
// terminal unreachable, so preserve their diagnostic text across that trap.
export function instantiateReactor(module, options = {}) {
  const compiled =
    module instanceof WebAssembly.Module
      ? module
      : new WebAssembly.Module(module);
  let x,
    diagnostics = "",
    ticks = 0n;
  const memory = () => x.memory;
  const view = () => new DataView(memory().buffer);
  const { psibase, env, psiserve_process, stats } = createTester({
    ...options,
    guest: () => x,
    memory,
  });
  const badfd = () => 8;
  const zeroSizes = (n, size) => {
    const v = view();
    v.setUint32(n >>> 0, 0, true);
    v.setUint32(size >>> 0, 0, true);
    return 0;
  };
  const sys = Object.assign(Object.create(null), {
    args_sizes_get: zeroSizes,
    args_get: () => 0,
    environ_sizes_get: zeroSizes,
    environ_get: () => 0,
    fd_close: badfd,
    fd_fdstat_get: badfd,
    fd_filestat_get: badfd,
    fd_prestat_get: badfd,
    fd_prestat_dir_name: badfd,
    fd_read: badfd,
    fd_seek: badfd,
    path_filestat_get: badfd,
    path_open: badfd,
    sched_yield: () => 0,
    clock_time_get(_clock, _precision, p) {
      view().setBigUint64(p >>> 0, ++ticks * 1000000n, true);
      return 0;
    },
    random_get(p, n) {
      const buf = range(memory(), p, n);
      for (let i = 0; i < buf.length; i += 65536)
        crypto.getRandomValues(buf.subarray(i, i + 65536));
      return 0;
    },
    fd_write(fd, iovs, count, written) {
      if (fd !== 1 && fd !== 2) return 8;
      if (count >>> 0 > 1024) throw Error("Too many diagnostic buffers");
      const v = view();
      let total = 0;
      for (let i = 0; i < count; i++) {
        const base = (iovs >>> 0) + i * 8;
        const p = v.getUint32(base, true),
          n = v.getUint32(base + 4, true);
        if (total + n > limit)
          throw Error("Diagnostic write exceeds the test limit");
        const part = range(memory(), p, n);
        const remaining = 16384 - diagnostics.length;
        if (remaining > 0)
          diagnostics += decode.decode(part.subarray(0, remaining));
        total += n;
      }
      v.setUint32(written >>> 0, total, true);
      return 0;
    },
    proc_exit(code) {
      throw Error("Test reactor requested process exit " + code);
    },
  });
  const imports = {
    wasi_snapshot_preview1: sys,
    env,
    psibase,
    psiserve_process,
  };
  for (const item of WebAssembly.Module.imports(compiled)) {
    const { module: ns, name, kind } = item;
    if (
      kind !== "function" ||
      !Object.hasOwn(imports, ns) ||
      !Object.hasOwn(imports[ns], name)
    )
      throw Error("Unsupported reactor import " + ns + "." + name);
  }
  x = new WebAssembly.Instance(compiled, imports).exports;
  function runTest(symbol) {
    if (
      !Object.hasOwn(x, symbol) ||
      typeof x[symbol] !== "function" ||
      x[symbol].length !== 0
    )
      throw Error("Expected a zero-argument test export: " + symbol);
    diagnostics = "";
    try {
      return x[symbol]();
    } catch (error) {
      const cause = error?.message ?? String(error);
      const detail = [cause, diagnostics.trim()].filter(Boolean).join("; ");
      throw Error(symbol + " failed: " + detail, {
        cause: error,
      });
    }
  }
  if (Object.hasOwn(x, "_initialize")) runTest("_initialize");
  return { exports: x, stats, runTest };
}
