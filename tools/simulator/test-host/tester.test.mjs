import assert from "node:assert/strict";
import test from "node:test";
import { createTester } from "./tester.mjs";

test("table opens use the selected guest's proxy polyfill", () => {
  const guest = {
    psibase_proxy_kv_open(db, prefix, length, mode) {
      assert.deepEqual([db, prefix, length, mode], [2, 64, 3, 1]);
      return 42;
    },
  };
  const { env } = createTester({ guest: () => guest });
  assert.equal(env.psibase_proxy_kv_open(2, 64, 3, 1), 42);
  assert.equal(env.psibase_proxy_kv_put, undefined);
});
