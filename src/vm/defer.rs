//! Deferred calls: `defer f()` and `defer do ... end`.
//!
//! The calls that wait for a block to exit are kept on one stack,
//! `VM::defers`, with a marker below those of each block. A block that exits
//! normally takes its own calls off again (`DeferPop`). An error skips that
//! code, so whatever catches the error runs what is left above the height the
//! stack had when it started: `VM::unwind_defers` here, or `run_coroutine`
//! for a coroutine, where a deferred call may yield.

use crate::vm::machine::VM;
use crate::vm::traceback::TraceFrame;
use crate::vm::value::Value;

/// An entry of `VM::defers`.
pub(crate) enum Deferred {
    /// The start of a block, with the values a `return` put aside until the
    /// block's calls have run.
    Block(Vec<Value>),
    /// A function and its arguments.
    Call(Vec<Value>),
}

impl Deferred {
    pub(crate) fn values(&self) -> &[Value] {
        match self {
            Self::Block(values) | Self::Call(values) => values,
        }
    }
}

/// An error on its way to whatever catches it, put aside while a deferred
/// call runs.
pub(crate) struct Unwinding {
    pub err: String,
    pub trace: Option<Vec<TraceFrame>>,
}

impl VM {
    pub(crate) fn defer_block(&mut self) {
        self.defers.push(Deferred::Block(Vec::new()));
    }

    /// The registers from `start`: `count` of them, or up to the stack top.
    fn run_of_values(&self, start: usize, count: u8) -> Vec<Value> {
        let end = if count == crate::bytecode::instruction::MULTRET {
            self.top
        } else {
            start + count as usize
        };
        let end = end.min(self.stack.len());
        self.stack.get(start..end).unwrap_or_default().to_vec()
    }

    /// Defers the call laid out from register `start`.
    pub(crate) fn defer_call(&mut self, start: usize, count: u8) -> Result<(), String> {
        let values = self.run_of_values(start, count);
        let callable = values.first().is_some_and(|f| {
            f.is_callable()
                || f.as_table()
                    .is_some_and(|t| t.borrow().metamethod("__call").is_some())
        });
        if !callable {
            // Failing here points at the `defer`, not at the block's end.
            return Err(format!(
                "attempt to defer a call to a {} value",
                values.first().map_or("nil", Value::type_name)
            ));
        }
        self.defers.push(Deferred::Call(values));
        Ok(())
    }

    /// Puts the values from register `start` aside in the `depth`th block
    /// from the top.
    pub(crate) fn defer_hold(&mut self, depth: u8, start: usize, count: u8) {
        let values = self.run_of_values(start, count);
        let block = self
            .defers
            .iter_mut()
            .rev()
            .filter_map(|entry| match entry {
                Deferred::Block(held) => Some(held),
                Deferred::Call(_) => None,
            })
            .nth(depth as usize);
        if let Some(held) = block {
            *held = values;
        }
    }

    /// Lays the next deferred call of the innermost block out from register
    /// `start`, or leaves the block: nil, then the values put aside in it.
    pub(crate) fn defer_pop(&mut self, start: usize) {
        let values = match self.defers.pop() {
            Some(Deferred::Call(values)) => values,
            Some(Deferred::Block(mut held)) => {
                held.insert(0, Value::NIL);
                held
            }
            None => vec![Value::NIL],
        };
        self.top = start + values.len();
        if self.top > self.stack.len() {
            self.stack.resize(self.top, Value::NIL);
        }
        for (slot, value) in self.stack[start..].iter_mut().zip(values) {
            *slot = value;
        }
    }

    /// Takes the newest deferred call above `base` off the stack, along with
    /// the blocks above it.
    pub(crate) fn next_deferred(&mut self, base: usize) -> Option<(Value, Vec<Value>)> {
        while self.defers.len() > base {
            if let Some(Deferred::Call(values)) = self.defers.pop() {
                let mut values = values.into_iter();
                return Some((values.next()?, values.collect()));
            }
        }
        None
    }

    /// Runs the deferred calls above `base` that the error `err` skipped,
    /// once the frames they belong to are gone, and returns the error to go
    /// on with. One that fails replaces the error, and the rest still run.
    /// An error that nothing may catch drops them instead.
    pub(crate) fn unwind_defers(&mut self, base: usize, mut err: String) -> String {
        while !self.must_unwind()
            && let Some((func, args)) = self.next_deferred(base)
        {
            let trace = self.error_trace.take();
            match self.call_function(func, &args) {
                Ok(_) => self.error_trace = trace,
                Err(newer) => {
                    self.note_error_here();
                    err = newer;
                }
            }
        }
        self.defers.truncate(base);
        err
    }

    /// Records where an error was raised, unless that is known already.
    pub(crate) fn note_error_here(&mut self) {
        if self.error_trace.is_none() {
            self.error_trace = Some(self.capture_trace());
        }
    }
}
