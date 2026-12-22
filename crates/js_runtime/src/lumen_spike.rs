//! SPIKE ONLY (`backend-lumen` feature, default off): evaluates the
//! Lumen JS engine (lucid-softworks/lumen, pinned git rev) as a
//! possible future backend behind the same boundary Boa serves
//! today. Nothing here is wired into the shipped engine path; the
//! feature exists so CI can compile and measure the three deciding
//! risks from the evaluation (embed API friction, reference-cycle
//! retention, interruptibility) before any adoption decision.
//!
//! Pin reconciliation: the evaluation read upstream HEAD
//! `e77da3afbfa2` (2026-12-21). This spike now pins our fork
//! `zulcoding/lumen` at `702e8f78ddb2`, which adds bounded-
//! execution fuel + host interrupt + collect-on-drop on that
//! evaluated HEAD, so Phase A safety is measured in the
//! A Browser context. Still spike only: Boa is the shipped
//! default and nothing here is wired into the engine path.

use lumen::embed::{Ctx, Value};
use lumen::{Completion, Engine, Termination};

/// Host state reached by native functions through `Ctx::op_state`
/// (Lumen native fns are bare `fn` pointers and cannot capture).
pub struct SpikeHost {
    pub title: String,
    pub host_calls: u64,
}

fn host_add(ctx: &mut Ctx, _this: Value, args: &[Value]) -> Result<Value, Value> {
    if let Some(host) = ctx.op_state().get_mut::<SpikeHost>() {
        host.host_calls += 1;
    }
    let a = args.first().and_then(Value::as_num_opt).unwrap_or(0.0);
    let b = args.get(1).and_then(Value::as_num_opt).unwrap_or(0.0);
    Ok(Value::Num(a + b))
}

/// Minimal embedder: one host function (`__hostAdd`) and one host
/// object (`document` with a `title` data property mirroring the
/// host-owned title), evaluated through the gated embed API.
pub struct LumenSpike {
    engine: Engine,
}

impl LumenSpike {
    pub fn new(title: &str) -> Self {
        let mut engine = Engine::new();
        engine.ctx().op_state().put(SpikeHost {
            title: title.to_string(),
            host_calls: 0,
        });
        engine.define_global("__hostAdd", 2, host_add);
        let document = Value::Obj(engine.ctx().new_object());
        let _ = engine
            .ctx()
            .set_member(&document, "title", Value::from_string(title.to_string()));
        let global = engine.global_this();
        let _ = engine.ctx().set_member(&global, "document", document);
        Self { engine }
    }

    /// Evaluate and render the completion as a string, or return
    /// the thrown error's `name: message`.
    pub fn eval_string(&mut self, src: &str) -> Result<String, String> {
        match self.engine.eval(src, false) {
            Ok(Completion::Value(v)) => Ok(v),
            Ok(Completion::Throw { name, message }) => Err(format!("{name}: {message}")),
            Err(e) => Err(format!("parse: {}", e.message)),
        }
    }

    /// Evaluate under a bounded-execution fuel budget (fork
    /// Phase A patch). Exhaustion is a host outcome, never a JS
    /// throw: `Err("terminated: fuel-exhausted")`, uncatchable
    /// by page `try/catch/finally`. Ordinary completion and
    /// thrown errors keep the `eval_string` contract. Re-arming
    /// fuel clears the previous termination record, so the
    /// engine stays usable for the next script.
    pub fn eval_string_bounded(&mut self, src: &str, fuel: u64) -> Result<String, String> {
        self.engine.set_fuel(Some(fuel));
        let out = self.eval_string(src);
        match self.engine.terminated() {
            Some(Termination::FuelExhausted) => Err("terminated: fuel-exhausted".to_string()),
            Some(Termination::Interrupted) => Err("terminated: interrupted".to_string()),
            None => out,
        }
    }

    /// Run Lumen's refcount cycle collector now; returns the
    /// number of heap objects reclaimed. The collector exists at
    /// the pin (`Interp::gc_collect`, trial-deletion over the
    /// allocation registry) and auto-runs past 100k live objects,
    /// but nothing collects on engine drop — a host that recycles
    /// engines per navigation must call this (or an upstream
    /// drop-time collect) before dropping, or cycles leak.
    pub fn collect_garbage(&mut self) -> i64 {
        self.engine.ctx().collect_garbage_for_host()
    }

    pub fn host_calls(&mut self) -> u64 {
        self.engine
            .ctx()
            .op_state()
            .get::<SpikeHost>()
            .map_or(0, |h| h.host_calls)
    }
}

/// Current process RSS in KiB from `/proc/self/status` (Linux).
/// `None` where unavailable; callers must not treat that as zero.
pub fn rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmRSS:")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

/// Build `count` JS reference cycles each retaining a ~64 KiB
/// string, then drop the whole engine. Returns
/// `(rss_before_kib, rss_after_drop_kib, built_count)`. The
/// fixture completion is asserted: a failed eval must fail the
/// probe, not silently produce a small RSS delta. Lumen has a
/// cycle collector; the fork pin also collects on engine
/// drop, so the retained delta measures allocator RSS
/// retention after collect, not a live cycle leak.
pub fn cycle_retention_probe(count: usize) -> (Option<u64>, Option<u64>, usize) {
    let before = rss_kib();
    let built = {
        let mut spike = LumenSpike::new("cycle-probe");
        let src = format!(
            "const keep=[]; for (let i=0;i<{count};i++) {{ \
               const a={{s:'x'.repeat(65536)+i}}; const b={{a}}; a.b=b; keep.push(a); }} \
             keep.length"
        );
        let out = spike
            .eval_string(&src)
            .unwrap_or_else(|e| panic!("cycle fixture eval failed: {e}"));
        let built: usize = out
            .parse()
            .unwrap_or_else(|_| panic!("cycle fixture count not numeric: {out}"));
        assert_eq!(built, count, "cycle fixture built {built}, want {count}");
        built
    };
    (before, rss_kib(), built)
}

/// Acyclic control for [`cycle_retention_probe`]: same count and
/// string payload, plain objects in an array, no back-reference.
/// Refcounting alone frees these on engine drop, so any retained
/// delta here is allocator/engine overhead, not cycle leak —
/// the comparison is what attributes the cycle delta.
pub fn acyclic_retention_probe(count: usize) -> (Option<u64>, Option<u64>, usize) {
    let before = rss_kib();
    let built = {
        let mut spike = LumenSpike::new("acyclic-probe");
        let src = format!(
            "const keep=[]; for (let i=0;i<{count};i++) {{ \
               keep.push({{s:'x'.repeat(65536)+i}}); }} \
             keep.length"
        );
        let out = spike
            .eval_string(&src)
            .unwrap_or_else(|e| panic!("acyclic fixture eval failed: {e}"));
        let built: usize = out
            .parse()
            .unwrap_or_else(|_| panic!("acyclic fixture count not numeric: {out}"));
        assert_eq!(built, count, "acyclic fixture built {built}, want {count}");
        built
    };
    (before, rss_kib(), built)
}

/// Same cycles, but unreachable before drop (`keep` cleared) and
/// the host collects explicitly. Returns
/// `(rss_before, rss_after_collect, reclaimed_objects,
/// rss_after_drop)`. This is the recycle strategy prototype:
/// collect-on-recycle should reclaim the cycle objects and keep
/// post-drop retention near zero.
pub fn cycle_collect_probe(count: usize) -> (Option<u64>, Option<u64>, i64, Option<u64>) {
    let before = rss_kib();
    let (after_collect, reclaimed) = {
        let mut spike = LumenSpike::new("cycle-collect-probe");
        let src = format!(
            "let keep=[]; for (let i=0;i<{count};i++) {{ \
               const a={{s:'x'.repeat(65536)+i}}; const b={{a}}; a.b=b; keep.push(a); }} \
             const built=keep.length; keep=null; built"
        );
        let out = spike
            .eval_string(&src)
            .unwrap_or_else(|e| panic!("cycle-collect fixture eval failed: {e}"));
        assert_eq!(
            out,
            count.to_string(),
            "cycle-collect fixture built {out}, want {count}"
        );
        let reclaimed = spike.collect_garbage();
        (rss_kib(), reclaimed)
    };
    (before, after_collect, reclaimed, rss_kib())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_host_fn_and_document_title() {
        let mut spike = LumenSpike::new("Spike Title");
        assert_eq!(spike.eval_string("1 + 2").unwrap(), "3");
        assert_eq!(spike.eval_string("__hostAdd(20, 22)").unwrap(), "42");
        assert_eq!(spike.host_calls(), 1);
        assert_eq!(spike.eval_string("document.title").unwrap(), "Spike Title");
        assert_eq!(
            spike
                .eval_string("document.title = 'Changed'; document.title")
                .unwrap(),
            "Changed"
        );
    }

    /// Same script subset on both backends: Boa (shipped) and
    /// Lumen (spike) must agree on rendered completions.
    #[test]
    fn subset_agrees_with_boa() {
        let scripts = [
            "[1,2,3].map(x => x * x).join(',')",
            "({a: 1, b: [2, 3]}).b.length + 'x'.repeat(3).length",
            "class P { #v = 7; get v() { return this.#v; } } new P().v",
            "Promise.resolve(41).then(v => v + 1); 'queued'",
            "try { null.x } catch (e) { e.name }",
            "`sum=${[1,2,3].reduce((a,b)=>a+b,0)}`",
        ];
        let mut lumen = LumenSpike::new("subset");
        let mut boa = boa_engine::Context::default();
        for src in scripts {
            let lumen_out = lumen.eval_string(src).unwrap();
            let boa_out = boa
                .eval(boa_engine::Source::from_bytes(src))
                .unwrap()
                .to_string(&mut boa)
                .unwrap()
                .to_std_string_escaped();
            assert_eq!(lumen_out, boa_out, "script: {src}");
        }
    }

    /// Phase A: fuel stops an infinite loop in-process (no
    /// supervisor kill), JS cannot catch it, and the engine
    /// remains usable after re-arming.
    #[test]
    fn fuel_terminates_loop_uncatchable_and_engine_reusable() {
        let mut spike = LumenSpike::new("fuel");
        assert_eq!(
            spike.eval_string_bounded("1 + 2", 100_000).unwrap(),
            "3"
        );
        assert_eq!(
            spike
                .eval_string_bounded(
                    "try { while (true) {} } catch (e) { 'caught' } finally { 'fin' }",
                    100_000
                )
                .unwrap_err(),
            "terminated: fuel-exhausted"
        );
        assert_eq!(
            spike.eval_string_bounded("6 * 7", 100_000).unwrap(),
            "42"
        );
    }

    /// Fixture benchmark: fixed compute script, both backends,
    /// timings printed for the CI log (no perf assertion — CI
    /// runners are noisy; the numbers are evidence, not a gate).
    #[test]
    fn fixture_benchmark_prints() {
        let src = "let s=0; for (let i=0;i<200000;i++) { s += Math.sqrt(i) % 7; } s.toFixed(3)";
        let mut lumen = LumenSpike::new("bench");
        let t = std::time::Instant::now();
        let lumen_out = lumen.eval_string(src).unwrap();
        let lumen_ms = t.elapsed().as_secs_f64() * 1000.0;
        let mut boa = boa_engine::Context::default();
        let t = std::time::Instant::now();
        let boa_out = boa
            .eval(boa_engine::Source::from_bytes(src))
            .unwrap()
            .to_string(&mut boa)
            .unwrap()
            .to_std_string_escaped();
        let boa_ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(lumen_out, boa_out);
        println!("BENCH fixture lumen_ms={lumen_ms:.2} boa_ms={boa_ms:.2} result={lumen_out}");
    }
}
