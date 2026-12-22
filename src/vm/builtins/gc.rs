//! `collectgarbage`.

use num_traits::ToPrimitive;

use crate::vm::machine::VM;
use crate::vm::value::Value;

/// An optional non-negative integer argument.
fn usize_arg(args: &[Value], idx: usize) -> Option<usize> {
    args.get(idx)
        .and_then(|v| v.as_int().and_then(|i| i.to_usize()))
}

pub fn builtin_collectgarbage(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let opt = args
        .first()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "collect".to_string());
    match opt.as_str() {
        "collect" => match vm.gc_collect() {
            Ok(()) => Ok(vec![Value::small_int(0)]),
            Err(err) => Err(err),
        },
        "stop" => {
            vm.gc.stop();
            Ok(vec![Value::NIL])
        }
        "restart" => {
            vm.gc.restart();
            Ok(vec![Value::NIL])
        }
        "count" => Ok(vec![Value::float(vm.gc.count_kb())]),
        "isrunning" => Ok(vec![Value::bool(vm.gc.is_running)]),
        "step" => {
            // As in Lua: `n` KiB of allocation's worth of work, or one basic
            // step for 0; starts a cycle when none is running. Returns true
            // when the step finished a cycle.
            let kib = usize_arg(args, 1).unwrap_or(0);
            let work = if kib == 0 {
                vm.gc.work_for(vm.gc.step_bytes)
            } else {
                vm.gc.work_for(kib.saturating_mul(1024))
            };
            let finished = vm.gc_step(work, true)?;
            Ok(vec![Value::bool(finished)])
        }
        "incremental" => {
            // collectgarbage("incremental", pause, stepmul, stepsize): sets
            // the parameters that are given (0 or nil keeps one) and returns
            // the previous mode.
            if let Some(pause) = usize_arg(args, 1).filter(|&n| n > 0) {
                vm.gc.pause_multiplier = pause;
            }
            if let Some(mul) = usize_arg(args, 2).filter(|&n| n > 0) {
                vm.gc.step_multiplier = mul;
            }
            if let Some(log2) = usize_arg(args, 3).filter(|&n| n > 0) {
                vm.gc.step_bytes = 1usize << log2.min(40);
            }
            Ok(vec![Value::str("incremental")])
        }
        "generational" => Err("the generational collector is not supported".to_string()),
        "setpause" => {
            let prev = vm.gc.pause_multiplier;
            if let Some(n) = usize_arg(args, 1) {
                vm.gc.pause_multiplier = n;
            }
            Ok(vec![Value::int(prev as i64)])
        }
        "setstepmul" => {
            let prev = vm.gc.step_multiplier;
            if let Some(n) = usize_arg(args, 1) {
                vm.gc.step_multiplier = n;
            }
            Ok(vec![Value::int(prev as i64)])
        }
        _ => Err(format!("unknown collectgarbage option '{}'", opt)),
    }
}
