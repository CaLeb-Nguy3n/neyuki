//! Builds struct instances. `Name { ... }` and `Name(t)` call the struct, a
//! table whose `__call` checks the fields and copies them into an instance.
//! The parser also leaves a description of the fields in the metatable (see
//! `lower_struct` in `src/parser/stmt.rs`), and with it the call is done here
//! without running that function.
//!
//! The function still has the last word: whatever is not a plain construction
//! (a missing or unknown field, a replaced `__call`, fields behind a
//! metatable, instances with a finalizer) is left to it.

use std::cell::RefCell;
use std::rc::Rc;

use crate::bytecode::instruction::MULTRET;
use crate::vm::machine::VM;
use crate::vm::value::{Value, VmTable};

// `FieldKind` in `src/parser/stmt.rs`.
// A required field, 0, is for `__call` to report.
const OPTIONAL: i64 = 1;
const CONSTANT: i64 = 2;
const COMPUTED: i64 = 3;

/// How to make the instance of a plain construction.
struct Plan {
    /// How many fields with a constant default are not given.
    constants: usize,
    /// Whether a field with a computed default is not given.
    computed: bool,
    /// Whether the argument can become the instance: nothing else has it.
    reusable: bool,
}

impl VM {
    /// Makes the call of the struct in register `callee` when the argument
    /// after it can become the instance without running any code of the
    /// program. Returns whether it did.
    #[cfg(neyuki_threaded)]
    #[inline(never)]
    pub(crate) fn construct_in_place(&mut self, callee: usize) -> bool {
        let Some(Plan {
            constants,
            computed: false,
            reusable: true,
        }) = self.plan_construction(callee)
        else {
            return false;
        };
        if constants > 0 && !self.fill_in_constants(callee, constants) {
            return false;
        }
        self.finish_construction(callee, false);
        true
    }

    /// Makes the call of the struct in register `callee` with the one
    /// argument after it, when that is a plain construction. Returns whether
    /// it was.
    pub(crate) fn construct(&mut self, callee: usize, retc: u8) -> Result<bool, String> {
        let Some(plan) = self.plan_construction(callee) else {
            return Ok(false);
        };
        // The instance stays in its register while defaults run, where the
        // collector sees it.
        let slot = callee + 1;
        if !plan.reusable {
            self.stack[slot] = self.copy_fields(slot)?;
        }
        if plan.constants > 0 || plan.computed {
            self.fill_in_defaults(callee)?;
        }
        self.finish_construction(callee, plan.computed);
        if retc == MULTRET {
            self.top = callee + 1;
        } else {
            for extra in callee + 1..callee + retc as usize {
                self.set_reg_grow(extra, Value::NIL);
            }
        }
        Ok(true)
    }

    /// Checks the call of the struct in register `callee` with the argument
    /// after it. `None` when it is not a plain construction.
    #[inline]
    fn plan_construction(&self, callee: usize) -> Option<Plan> {
        let structure = self.stack[callee].as_table()?;
        let given = self.stack.get(callee + 1)?.as_table()?;
        let structure_ref = structure.borrow();
        let meta = structure_ref.metatable.as_ref()?.borrow();
        // The declaration makes the metatable with these two fields.
        let mut entries = meta.fields.iter();
        let (call_name, call) = entries.next()?;
        let (description_name, description) = entries.next()?;
        if call_name.0.str != "__call" || description_name.0.str != "__struct" {
            return None;
        }
        let description = description.as_table()?;
        let description = description.borrow();
        let [target, declared_call, fields @ ..] = description.array.as_slice() else {
            return None;
        };
        let intact = target.as_table()?.as_ptr() == structure.as_ptr()
            && call.as_closure()?.as_ptr() == declared_call.as_closure()?.as_ptr();
        if !intact || structure_ref.fields.iter().any(|(k, _)| k.0.str == "__gc") {
            return None;
        }

        let given_ref = given.borrow();
        if given_ref.metatable.is_some()
            || !given_ref.array.is_empty()
            || given_ref.general.is_some()
            || given_ref.co_state.is_some()
        {
            return None;
        }
        let mut found = 0;
        let mut constants = 0;
        let mut computed = false;
        for field in fields.as_chunks::<3>().0 {
            let name = field[0].as_str_ref()?;
            let value = given_ref.fields.get_by_vmstr(name.as_ptr(), name.vm_str());
            if value.is_some_and(|v| !v.is_nil()) {
                found += 1;
                continue;
            }
            match field[1].as_int()? {
                OPTIONAL => {}
                CONSTANT => constants += 1,
                COMPUTED => computed = true,
                _ => return None,
            }
        }
        if given_ref.fields.values().filter(|v| !v.is_nil()).count() != found {
            return None;
        }
        Some(Plan {
            constants,
            computed,
            // The register's reference and the one made to count them.
            reusable: !given_ref.frozen && Rc::strong_count(&given.to_rc()) == 2,
        })
    }

    /// Sets the `missing` fields with a constant default that the table after
    /// register `callee` does not have. Returns whether it could.
    #[cfg(neyuki_threaded)]
    fn fill_in_constants(&mut self, callee: usize, missing: usize) -> bool {
        let given = &self.stack[callee + 1];
        let (Some(structure), Some(table)) = (self.stack[callee].as_table(), given.as_table())
        else {
            return false;
        };
        let structure = structure.borrow();
        let Some(meta) = &structure.metatable else {
            return false;
        };
        let description = meta.borrow().get_str("__struct");
        let Some(description) = description.as_table() else {
            return false;
        };
        let description = description.borrow();
        let mut table = table.borrow_mut();
        table.fields.reserve(missing);
        for [name, kind, default] in description.array.get(2..).unwrap_or(&[]).as_chunks::<3>().0 {
            let Some(name) = name.as_str_ref() else {
                return false;
            };
            if kind.as_int() == Some(CONSTANT)
                && table
                    .fields
                    .get_by_vmstr(name.as_ptr(), name.vm_str())
                    .is_none_or(|v| v.is_nil())
            {
                self.gc.write_barrier(given, default);
                table.fields.insert(name.to_str_ref(), default.clone());
            }
        }
        true
    }

    /// Sets the fields with a default that the instance after register
    /// `callee` does not have, in the order they are declared.
    fn fill_in_defaults(&mut self, callee: usize) -> Result<(), String> {
        let description = {
            let structure = self.stack[callee].as_table().ok_or("struct expected")?;
            let structure = structure.borrow();
            let meta = structure.metatable.as_ref().ok_or("struct expected")?;
            meta.borrow().get_str("__struct")
        };
        let slot = callee + 1;
        let mut at = 2;
        loop {
            let (name, kind, default) = {
                let fields = description.as_table().ok_or("struct expected")?;
                let fields = fields.borrow();
                let Some([name, kind, default]) = fields.array.get(at..at + 3) else {
                    return Ok(());
                };
                (name.clone(), kind.as_int(), default.clone())
            };
            at += 3;
            if !matches!(kind, Some(CONSTANT | COMPUTED))
                || VM::table_get_fast(&self.stack[slot], &name).is_some_and(|v| !v.is_nil())
            {
                continue;
            }
            let value = if kind == Some(COMPUTED) {
                let results = self.call_function(default, &[])?;
                results.into_iter().next().unwrap_or(Value::NIL)
            } else {
                default
            };
            self.gc.write_barrier(&self.stack[slot], &value);
            if let Some(table) = self.stack[slot].as_table() {
                table.borrow_mut().raw_set(name, value)?;
            }
        }
    }

    /// Makes the table after register `callee` an instance of the struct in
    /// it, and puts it there as the result of the call. When `check_gc` is
    /// true (computed defaults ran arbitrary script code), re-checks whether
    /// the struct gained a callable `__gc` and pins the instance if so.
    #[inline]
    fn finish_construction(&mut self, callee: usize, check_gc: bool) {
        let instance = std::mem::replace(&mut self.stack[callee + 1], Value::NIL);
        self.gc.write_barrier(&instance, &self.stack[callee]);
        let structure = std::mem::replace(&mut self.stack[callee], Value::NIL);
        if let (Some(table), Ok(structure)) = (instance.as_table(), structure.into_table()) {
            let has_gc = check_gc
                && structure
                    .borrow()
                    .fields
                    .get("__gc")
                    .is_some_and(Value::is_callable);
            let t_rc = table.to_rc();
            if has_gc {
                self.gc.ensure_table_registered(&t_rc);
                self.gc.pin_table(&t_rc);
            }
            t_rc.borrow_mut().metatable = Some(structure);
        }
        self.stack[callee] = instance;
    }

    /// A new table with the fields of the one in register `source`.
    fn copy_fields(&mut self, source: usize) -> Result<Value, String> {
        if self.gc.step_due() {
            self.gc_auto_step()?;
        }
        let copy = {
            let given = self.stack[source].as_table().ok_or("table expected")?;
            let given = given.borrow();
            let mut copy = VmTable::with_capacity(0, given.fields.len());
            for (name, value) in given.fields.iter().filter(|(_, v)| !v.is_nil()) {
                copy.fields.insert(name.clone(), value.clone());
            }
            copy
        };
        let copy = Rc::new(RefCell::new(copy));
        self.gc.register_table(&copy);
        Ok(Value::table(copy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many tables `body` makes, run after the declarations.
    fn tables_made(body: &str) -> usize {
        let source = format!(
            "struct V {{ x: number, y: number = 0 }}
local m = {{ V = V }}
local function id(v) return v end
local fields = {{ x = 1 }}
collectgarbage(\"stop\")
local before = tables()
{body}
return tables() - before"
        );
        fn tables(vm: &mut VM, _: &[Value]) -> Result<Vec<Value>, String> {
            Ok(vec![Value::from_usize(vm.gc.total_allocations)])
        }
        let mut vm = VM::new();
        vm.register_native(crate::native_def!("tables", tables));
        let proto = crate::compiler::compile_program(
            &source,
            "<test>",
            crate::compiler::Options::UNCHECKED,
        )
        .expect("compiles");
        let made = vm.execute_module(proto).expect("runs");
        made.as_int().expect("a count") as usize
    }

    #[test]
    fn a_literal_becomes_the_instance() {
        for body in [
            "local v = V { x = 1, y = 2 }",
            "local v = m.V { x = 1 }",
            "local v = m.V { x = id(1), y = id(2) }",
            "local v = m.V { x = if id(true) then 1 else 2 }",
            "local v = id(m.V { x = id(1) })",
            "local v = (function() return m.V { x = 1 } end)()",
            "local v = (function() return m.V { x = id(1) } end)()",
        ] {
            assert_eq!(tables_made(body), 1, "{body}");
        }
    }

    #[test]
    fn a_table_in_use_is_copied() {
        assert_eq!(tables_made("local v = V(fields)"), 1);
        assert_eq!(tables_made("local v = V(id(fields))"), 1);
        assert_eq!(
            tables_made("local t = { x = 1 } local v = V(t) assert(t != v)"),
            2
        );
    }
}
