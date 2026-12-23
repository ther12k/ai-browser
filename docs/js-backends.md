# JavaScript backend boundary

**Boa is the only page backend.** `tab_renderer` keeps using `Box<dyn JsEngine>`
with `JsRuntime` (Boa). The shell, renderer configuration, IPC, DOM bindings and
sandbox do not select Lumen. Enabling the Cargo feature cannot change which VM
handles a page. The default renderer dependency graph does not compile Lumen
(the revision is still recorded in `Cargo.lock`).

## Trusted fixtures

`js_runtime` separates VM evaluation (`VmBackend`, internal) from the page
contract (`JsEngine`). Boa runs the same VM adapter for page scripts and fixture
scripts. The fixture API accepts a typed startup selection and has no document,
policy, IPC, network, filesystem or module loader. The Boa fixture
context is built explicitly with Boa's `IdleModuleLoader` (the page
context keeps Boa's default loader), so fixture scripts cannot load
filesystem modules. The only injected
native function is `hostAdd(number, number)`. Both adapters check the same source-size
cap, ignore completion values, and do not drain promise jobs. Each keeps one
realm across calls. The same numeric fuel value is **not** a performance or
resource equivalence: Boa caps each loop's iterations, recursion and VM stack;
Lumen consumes evaluator/VM fuel. Neither is a general time or heap limit.

```rust
use js_runtime::{FixtureRuntime, JsBackend};

let mut vm = FixtureRuntime::new(JsBackend::default(), 1_000)?;
vm.eval("if (hostAdd(20, 22) !== 42) throw 1;")?;
```

Pass `JsBackend::Lumen` explicitly with the `backend-lumen` feature. Requesting
Lumen without that feature returns `LumenNotBuilt`. No script is ever retried on
another VM: it may already have run in part. To roll back in fixtures, drop the
old runtime and create a fresh Boa runtime; to omit the experimental dependency
from the build, drop the feature. Browser rollback needs no config or state
migration because its backend never changed.

```sh
cargo test --locked -p js_runtime --test backend_contract
cargo test --locked -p js_runtime --features backend-lumen
```

The feature run executes the **same** fixture contract on both engines: JS
semantics, a native host call, persistent bindings, input cap, fuel abort and
reuse, drop/recreate, and rollback. Each backend runs in a watchdog-supervised
child; watchdog kill fails the contract. Existing DOM/event/history tests still
exercise Boa only. This is not Test262, a renderer parity run, or a leak/RSS
measurement.

## Gate before page use

The optional Lumen dependency is pinned at
`702e8f78ddb224aef59e676f688160267c30b2c1` (`zulcoding/lumen`, MIT, `embed`
only). The fixture adapter leaves JIT off, removes the pin's test-harness and
blocking globals before use, and limits itself to one active fixture realm per
host thread because the pin shares GC and `Symbol.for` state on a thread. These
are fixture constraints, not a sandbox claim. The pin collects before dropping
its interpreter, which does not prove reclamation of cycles still rooted at that
point. Use short-lived processes for Lumen fixture runs. Do not pass downloaded
page scripts to this API.

To become eligible for a genuine renderer switch, Lumen needs a complete
`JsEngine` implementation (DOM including accessors/proxies, event callbacks,
history and navigation reports), the same browser contract suite and process
regressions as Boa, measured termination across entry points, and teardown and
isolation evidence in the renderer sandbox. Then introduce host-owned startup
selection, with Boa default and no live engine swap or failed-script replay.
No change to the release candidate, physical display evidence or G-REAL HOLD.
