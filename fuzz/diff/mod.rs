//! Differential fuzzing of the two backends: random programs run on the
//! bytecode VM and as native executables (`neyuki build --native`), and
//! whatever they print and whether they fail must agree.

pub mod gen_program;
pub mod random;
