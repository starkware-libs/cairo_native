//! # VM resource table
//!
//! The Cairo VM reports two numbers for a contract call: the step count and the memory hole count.
//! This module computes both numbers for each exit of each Sierra statement, from the CASM code
//! of the contract. The compiled contract then adds constants and reports the VM values.
//!
//! ## Steps
//!
//! One step is one executed CASM instruction. The step count of a statement exit is the number of
//! instructions on the path from the start of the statement to that exit.
//!
//! ## Memory holes
//!
//! A memory hole is a cell that `ap` passed and that no instruction operand addressed. The VM marks
//! the `dst`, `op0` and `op1` addresses of each instruction as accessed. A write from a hint does
//! not mark the cell.
//!
//! The analysis follows each function and tracks the cells that are passed and not accessed. It
//! adds one hole when `ap` passes a cell that is not accessed. It removes one hole when an
//! instruction accesses such a cell.
//!
//! ## Syscall responses
//!
//! The results of a syscall are references to cells of the syscall segment. A result cell is
//! accessed only when a later statement stores the result. A result that the contract drops
//! leaves holes. [`ResponseAnalysis`] follows the result variables of each function. It adds the
//! result cells as holes at the syscall and removes them at the first store.
//!
//! ## Costs that the runtime counts
//!
//! The helper code of `felt252_dict_squash` has loops, so its cost depends on the dictionary. The
//! analysis does not enter that code. The runtime computes its cost at each squash.
//!
//! ## Soundness
//!
//! The table holds a cost only when the cost is the same for every execution. If the state of a
//! cell differs between two paths and an instruction accesses that cell, the builder returns
//! [`VmResourcesError::PathDependentCell`]. The caller must then run the contract in the VM.

use cairo_lang_sierra::{
    extensions::{
        core::{CoreLibfunc, CoreType},
        ConcreteLibfunc,
    },
    program::{BranchTarget, Program, Statement},
    program_registry::ProgramRegistry,
};
use cairo_lang_sierra_type_size::get_type_size_map;
use cairo_lang_starknet_classes::{
    casm_contract_class::CasmContractClass, contract_class::ContractClass,
};
use num_bigint::BigUint;
use num_traits::{Num, ToPrimitive};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Bias of the three 16-bit offsets of an instruction.
const OFFSET_BIAS: i64 = 1 << 15;
/// Bit position of the first flag in an instruction word.
const FLAGS_SHIFT: u32 = 48;
/// The `ret` instruction. Blockifier appends one `ret` after the program.
const RET_INSTRUCTION: u64 = 0x208b_7fff_7fff_7ffe;
/// The Stark field prime, in hexadecimal.
const PRIME_HEX: &str = "800000000000011000000000000000000000000000000000000000000000001";
/// Upper bound of the work in one function. A function that needs more is not supported.
const MAX_FUNCTION_ROUNDS: usize = 4_000_000;

const FLAG_DST_FP: u64 = 1 << 0;
const FLAG_OP0_FP: u64 = 1 << 1;
const FLAG_OP1_IMM: u64 = 1 << 2;
const FLAG_OP1_FP: u64 = 1 << 3;
const FLAG_OP1_AP: u64 = 1 << 4;
const FLAG_RES_ADD: u64 = 1 << 5;
const FLAG_JUMP_ABS: u64 = 1 << 7;
const FLAG_JUMP_REL: u64 = 1 << 8;
const FLAG_JNZ: u64 = 1 << 9;
const FLAG_AP_ADD: u64 = 1 << 10;
const FLAG_AP_ADD1: u64 = 1 << 11;
const FLAG_CALL: u64 = 1 << 12;
const FLAG_RET: u64 = 1 << 13;
const FLAG_ASSERT_EQ: u64 = 1 << 14;
/// Bit position of the opcode extension in an instruction word.
const OPCODE_EXTENSION_SHIFT: u32 = 63;
/// Largest opcode extension that the VM decodes. The extensions are Blake, Blake with
/// finalization, and QM31.
const MAX_OPCODE_EXTENSION: u128 = 3;
/// Libfunc whose helper code has a cost that depends on the dictionary. The runtime counts the
/// helper code, see `dict_squash_vm_cost` in the runtime.
const DICT_SQUASH: &str = "felt252_dict_squash";

/// Reason why a contract has no VM resource table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VmResourcesError {
    #[error("the CASM instruction at offset {0} is not supported")]
    UnsupportedInstruction(usize),
    #[error("the memory holes at offset {0} depend on the execution path")]
    PathDependentCell(usize),
    #[error("the instruction at offset {0} belongs to two functions")]
    SharedCode(usize),
    #[error("the function at offset {0} is too large to analyse")]
    FunctionTooLarge(usize),
    #[error("statement {0} calls helper code with a cost that is not fixed")]
    UnsupportedHelper(usize),
    #[error("statement {0} uses a syscall result in a way that is not supported")]
    UnsupportedResponseUse(usize),
    #[error("the syscall result that statement {0} stores depends on the execution path")]
    PathDependentResponse(usize),
    #[error("the program registry is not valid: {0}")]
    Registry(String),
    #[error("the cost of statement {0} depends on its operands and no rule selects the cost")]
    VariableCost(usize),
    #[error("the statement offsets do not match the program")]
    MalformedInput,
}

/// Cost of one path through a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cost {
    /// Number of executed CASM instructions.
    pub steps: u64,
    /// Change of the memory hole count. A statement can fill holes that an earlier one made.
    pub holes: i64,
}

/// Costs of every statement exit of a program.
///
/// ## Layout
///
/// `exits[statement][branch]` holds the possible costs of that exit, in ascending order. A return
/// statement has one exit. One cost means that the cost is fixed. More than one cost means that
/// the path inside the statement depends on the operand values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmResourceTable {
    pub exits: Vec<Vec<Vec<Cost>>>,
}

/// Decoded CASM instruction. Only the fields that the analysis needs.
#[derive(Debug, Clone, Copy)]
struct Instruction {
    /// Size in words: 2 with an immediate, 1 without.
    size: usize,
    /// Immediate value, when it fits a signed 64-bit integer.
    imm: Option<i64>,
    has_imm: bool,
    /// (is fp based, offset) of the destination operand.
    dst: (bool, i64),
    /// (is fp based, offset) of the first operand.
    op0: (bool, i64),
    /// (is fp based, offset) of the second operand, when it is register based.
    op1: Option<(bool, i64)>,
    ap_add: i64,
    call: bool,
    ret: bool,
    jnz: bool,
    jump_rel: bool,
    jump_abs: bool,
    /// The instruction `[fp - 1] = [fp - 1] + 1`. It cannot hold. The compiler emits it for an
    /// unreachable failure, so control never continues after it.
    fail: bool,
}

/// State of a cell that the analysis tracks. An absent cell is accessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cell {
    /// `ap` passed the cell and no instruction accessed it.
    Untouched,
    /// An instruction accessed the cell and `ap` did not pass it yet.
    Ahead,
    /// The state of the cell is not the same on every path.
    Differs,
}

/// Abstract state before one instruction.
///
/// `ap_offset` is `ap - fp` when it is known. Cells in `fp_cells` have an offset from `fp`. When
/// `ap_offset` is not known, the cells since the last unknown `ap` change are in `ap_cells`, with
/// an offset from `ap`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct State {
    ap_offset: Option<i64>,
    fp_cells: BTreeMap<i64, Cell>,
    ap_cells: BTreeMap<i64, Cell>,
}

impl State {
    /// Change to the form that names the recent cells from `ap`.
    fn into_relative(mut self) -> Self {
        if let Some(offset) = self.ap_offset.take() {
            self.ap_cells = self
                .fp_cells
                .iter()
                .map(|(k, v)| (k - offset, *v))
                .collect();
            self.fp_cells.retain(|_, cell| *cell != Cell::Ahead);
        }
        self
    }

    /// Merge the states of two paths that reach the same instruction.
    fn join(self, other: &State) -> State {
        let (a, b) = if self.ap_offset == other.ap_offset {
            (self, other.clone())
        } else {
            (self.into_relative(), other.clone().into_relative())
        };
        State {
            ap_offset: a.ap_offset,
            fp_cells: join_cells(&a.fp_cells, &b.fp_cells),
            ap_cells: join_cells(&a.ap_cells, &b.ap_cells),
        }
    }
}

fn join_cells(a: &BTreeMap<i64, Cell>, b: &BTreeMap<i64, Cell>) -> BTreeMap<i64, Cell> {
    a.keys()
        .chain(b.keys())
        .map(|key| {
            let cell = match (a.get(key), b.get(key)) {
                (Some(x), Some(y)) if x == y => *x,
                _ => Cell::Differs,
            };
            (*key, cell)
        })
        .collect()
}

/// Code range and branch targets of one Sierra statement.
struct StatementInfo {
    start: usize,
    end: usize,
    /// Target statement of each branch. Empty for a return statement.
    targets: Vec<usize>,
    is_return: bool,
    /// The runtime counts the helper functions of the statement.
    runtime_helpers: bool,
}

/// Analysis of the stack holes of one program.
struct StackAnalysis<'a> {
    bytecode: &'a [BigUint],
    prime: BigUint,
    statements: Vec<StatementInfo>,
    /// Statements that control cannot leave. The compiler emits no code after them.
    dead: HashSet<usize>,
    /// Statements that have code, sorted by start offset.
    code: Vec<usize>,
    /// Offsets of the Sierra function entry points.
    function_entries: HashSet<usize>,
    instructions: HashMap<usize, Instruction>,
    /// Change of `ap` by each analysed function, when it is fixed.
    ap_changes: HashMap<usize, Option<i64>>,
    in_progress: HashSet<usize>,
    /// Hole change of each instruction.
    hole_changes: HashMap<usize, i64>,
    /// Entry offset of the function that owns each instruction.
    owners: HashMap<usize, usize>,
}

impl<'a> StackAnalysis<'a> {
    fn new(
        program: &Program,
        bytecode: &'a [BigUint],
        statement_offsets: &[(usize, usize)],
    ) -> Result<Self, VmResourcesError> {
        if statement_offsets.len() != program.statements.len() {
            return Err(VmResourcesError::MalformedInput);
        }
        let runtime_helper_libfuncs: HashSet<_> = program
            .libfunc_declarations
            .iter()
            .filter(|declaration| declaration.long_id.generic_id.0 == DICT_SQUASH)
            .map(|declaration| &declaration.id)
            .collect();
        let statements: Vec<StatementInfo> = program
            .statements
            .iter()
            .zip(statement_offsets)
            .enumerate()
            .map(|(index, (statement, &(start, end)))| match statement {
                Statement::Invocation(invocation) => StatementInfo {
                    start,
                    end,
                    targets: invocation
                        .branches
                        .iter()
                        .map(|branch| match &branch.target {
                            BranchTarget::Fallthrough => index + 1,
                            BranchTarget::Statement(target) => target.0,
                        })
                        .collect(),
                    is_return: false,
                    runtime_helpers: runtime_helper_libfuncs.contains(&invocation.libfunc_id),
                },
                Statement::Return(_) => StatementInfo {
                    start,
                    end,
                    targets: Vec::new(),
                    is_return: true,
                    runtime_helpers: false,
                },
            })
            .collect();
        if statements.iter().any(|s| {
            s.start > s.end
                || s.end > bytecode.len()
                || s.targets.iter().any(|t| *t >= statements.len())
        }) {
            return Err(VmResourcesError::MalformedInput);
        }

        // An invocation with no branch never returns control. An empty statement is dead when all
        // its targets are dead.
        let mut dead: HashSet<usize> = (0..statements.len())
            .filter(|i| !statements[*i].is_return && statements[*i].targets.is_empty())
            .collect();
        loop {
            let more: Vec<usize> = (0..statements.len())
                .filter(|i| {
                    let s = &statements[*i];
                    !dead.contains(i)
                        && s.start == s.end
                        && !s.targets.is_empty()
                        && s.targets.iter().all(|t| dead.contains(t))
                })
                .collect();
            if more.is_empty() {
                break;
            }
            dead.extend(more);
        }

        let mut code: Vec<usize> = (0..statements.len())
            .filter(|i| statements[*i].end > statements[*i].start)
            .collect();
        code.sort_by_key(|i| statements[*i].start);

        let function_entries = program
            .funcs
            .iter()
            .map(|function| statements.get(function.entry_point.0).map(|s| s.start))
            .collect::<Option<HashSet<usize>>>()
            .ok_or(VmResourcesError::MalformedInput)?;

        Ok(Self {
            bytecode,
            prime: BigUint::from_str_radix(PRIME_HEX, 16).expect("the prime constant is valid"),
            statements,
            dead,
            code,
            function_entries,
            instructions: HashMap::new(),
            ap_changes: HashMap::new(),
            in_progress: HashSet::new(),
            hole_changes: HashMap::new(),
            owners: HashMap::new(),
        })
    }

    fn instruction(&mut self, pc: usize) -> Result<Instruction, VmResourcesError> {
        if let Some(instruction) = self.instructions.get(&pc) {
            return Ok(*instruction);
        }
        let unsupported = VmResourcesError::UnsupportedInstruction(pc);
        // The word after the program is the `ret` that blockifier appends.
        let word = match self.bytecode.get(pc) {
            Some(word) => word.to_u128().ok_or(unsupported.clone())?,
            None if pc == self.bytecode.len() => u128::from(RET_INSTRUCTION),
            None => return Err(unsupported),
        };
        if word >> OPCODE_EXTENSION_SHIFT > MAX_OPCODE_EXTENSION {
            return Err(unsupported);
        }
        // An instruction with an opcode extension addresses its operands and changes `ap` in the
        // same way as a plain instruction. Only the plain part of the word matters.
        let word = (word & ((1 << OPCODE_EXTENSION_SHIFT) - 1)) as u64;
        let flags = word >> FLAGS_SHIFT;
        let offset = |shift: u32| ((word >> shift) & 0xffff) as i64 - OFFSET_BIAS;
        let has_imm = flags & FLAG_OP1_IMM != 0;
        let imm = if has_imm {
            let value = self.bytecode.get(pc + 1).ok_or(unsupported.clone())?;
            if *value > &self.prime >> 1 {
                (&self.prime - value).to_i64().map(|v| -v)
            } else {
                value.to_i64()
            }
        } else {
            None
        };
        let dst = (flags & FLAG_DST_FP != 0, offset(0));
        let op0 = (flags & FLAG_OP0_FP != 0, offset(16));
        let op1 = if flags & FLAG_OP1_FP != 0 {
            Some((true, offset(32)))
        } else if flags & FLAG_OP1_AP != 0 {
            Some((false, offset(32)))
        } else {
            None
        };
        let call = flags & FLAG_CALL != 0;
        let mut ap_add = if call { 2 } else { 0 };
        if flags & FLAG_AP_ADD != 0 {
            ap_add += imm.ok_or(unsupported.clone())?;
        }
        if flags & FLAG_AP_ADD1 != 0 {
            ap_add += 1;
        }
        if ap_add < 0 {
            return Err(unsupported);
        }
        let instruction = Instruction {
            size: if has_imm { 2 } else { 1 },
            imm,
            has_imm,
            dst,
            op0,
            op1,
            ap_add,
            call,
            ret: flags & FLAG_RET != 0,
            jnz: flags & FLAG_JNZ != 0,
            jump_rel: flags & FLAG_JUMP_REL != 0,
            jump_abs: flags & FLAG_JUMP_ABS != 0,
            fail: flags & FLAG_ASSERT_EQ != 0
                && flags & FLAG_RES_ADD != 0
                && dst == (true, -1)
                && op0 == (true, -1)
                && imm == Some(1),
        };
        self.instructions.insert(pc, instruction);
        Ok(instruction)
    }

    /// Statement that holds the code at `pc`, if any.
    fn statement_at(&self, pc: usize) -> Option<usize> {
        let position = self
            .code
            .partition_point(|index| self.statements[*index].start <= pc);
        let index = *self.code.get(position.checked_sub(1)?)?;
        (pc < self.statements[index].end).then_some(index)
    }

    /// Return true when the runtime counts the cost of the helper function at `entry`.
    ///
    /// The cost of such a helper depends on run-time data. The analysis does not enter it. The
    /// change of `ap` is unknown after the call, so each cell of the helper frame counts as
    /// accessed here. The runtime adds the holes of the helper frame.
    fn is_runtime_helper(&self, entry: usize) -> bool {
        !self.function_entries.contains(&entry)
            && self
                .statement_at(entry)
                .is_some_and(|index| self.statements[index].runtime_helpers)
    }

    fn jump_target(pc: usize, imm: Option<i64>) -> Result<usize, VmResourcesError> {
        imm.and_then(|imm| usize::try_from(pc as i64 + imm).ok())
            .ok_or(VmResourcesError::UnsupportedInstruction(pc))
    }

    /// Offsets that control can reach directly after the instruction at `pc`.
    ///
    /// A call continues after the call instruction. The callee is a separate function.
    fn successors(&mut self, pc: usize) -> Result<Vec<usize>, VmResourcesError> {
        let instruction = self.instruction(pc)?;
        let next = pc + instruction.size;
        if instruction.ret || instruction.fail {
            return Ok(Vec::new());
        }
        if instruction.jump_abs {
            return Err(VmResourcesError::UnsupportedInstruction(pc));
        }
        let all: Vec<usize> = if instruction.call {
            if !instruction.jump_rel {
                return Err(VmResourcesError::UnsupportedInstruction(pc));
            }
            Self::jump_target(pc, instruction.imm)?;
            vec![next]
        } else if instruction.jnz {
            vec![next, Self::jump_target(pc, instruction.imm)?]
        } else if instruction.jump_rel && instruction.has_imm {
            vec![Self::jump_target(pc, instruction.imm)?]
        } else if instruction.jump_rel {
            // A jump table. Each later instruction of the statement is a row of the table.
            let end = self
                .statement_at(pc)
                .map(|index| self.statements[index].end)
                .ok_or(VmResourcesError::UnsupportedInstruction(pc))?;
            let mut rows = Vec::new();
            let mut row = next;
            while row < end {
                rows.push(row);
                row += self.instruction(row)?.size;
            }
            rows.push(end);
            rows
        } else {
            vec![next]
        };
        // Drop the edges that enter a dead statement. Such a branch never executes.
        let live = |target: &usize| match self.statement_at(pc) {
            None => true,
            Some(index) => {
                let mut entered = self.statements[index]
                    .targets
                    .iter()
                    .filter(|t| self.statements[**t].start == *target)
                    .peekable();
                entered.peek().is_none() || entered.any(|t| !self.dead.contains(t))
            }
        };
        Ok(all.into_iter().filter(live).collect())
    }

    /// Apply the instruction at `pc` to `state`. Return the new state and the hole change.
    fn apply(&mut self, pc: usize, mut state: State) -> Result<(State, i64), VmResourcesError> {
        let instruction = self.instruction(pc)?;
        let differs = VmResourcesError::PathDependentCell(pc);
        let mut holes = 0;

        for (is_fp, offset) in [
            Some(instruction.dst),
            Some(instruction.op0),
            instruction.op1,
        ]
        .into_iter()
        .flatten()
        {
            // Cells below `fp` are the arguments and the return data of the frame. They are
            // always accessed.
            let (cells, key, passed) = match (is_fp, state.ap_offset) {
                (true, _) if offset < 0 => continue,
                (true, ap_offset) => (
                    &mut state.fp_cells,
                    offset,
                    ap_offset.is_none_or(|ap_offset| offset < ap_offset),
                ),
                (false, Some(ap_offset)) if ap_offset + offset < 0 => continue,
                (false, Some(ap_offset)) => (&mut state.fp_cells, ap_offset + offset, offset < 0),
                (false, None) => (&mut state.ap_cells, offset, offset < 0),
            };
            match (cells.get(&key), passed) {
                (Some(Cell::Differs), _) => return Err(differs),
                (Some(Cell::Untouched), true) => {
                    cells.remove(&key);
                    holes -= 1;
                }
                (_, true) => {}
                (_, false) => {
                    cells.insert(key, Cell::Ahead);
                }
            }
        }

        for index in 0..instruction.ap_add {
            let (cells, key) = match state.ap_offset {
                Some(ap_offset) => (&mut state.fp_cells, ap_offset + index),
                None => (&mut state.ap_cells, index),
            };
            match cells.get(&key) {
                Some(Cell::Differs) => return Err(differs),
                Some(Cell::Ahead) => {
                    cells.remove(&key);
                }
                _ => {
                    cells.insert(key, Cell::Untouched);
                    holes += 1;
                }
            }
        }
        let mut shift = instruction.ap_add;

        if instruction.call {
            let callee = Self::jump_target(pc, instruction.imm)?;
            match self.function(callee)? {
                // The cells of the callee frame are accessed or are holes of the callee.
                Some(change) => shift += change,
                None => {
                    state.fp_cells.retain(|_, cell| *cell != Cell::Ahead);
                    state.ap_cells.clear();
                    state.ap_offset = None;
                    shift = 0;
                }
            }
        }
        match &mut state.ap_offset {
            Some(ap_offset) => *ap_offset += shift,
            None if shift != 0 => {
                state.ap_cells = state
                    .ap_cells
                    .iter()
                    .map(|(k, v)| (k - shift, *v))
                    .collect();
            }
            None => {}
        }
        Ok((state, holes))
    }

    /// Analyse the function at `entry`. Return its change of `ap`, or `None` when the change is
    /// not fixed. A function in a recursion cycle has no fixed change.
    fn function(&mut self, entry: usize) -> Result<Option<i64>, VmResourcesError> {
        if let Some(change) = self.ap_changes.get(&entry) {
            return Ok(*change);
        }
        if self.is_runtime_helper(entry) {
            return Ok(None);
        }
        if !self.in_progress.insert(entry) {
            return Ok(None);
        }

        let mut states: HashMap<usize, State> = HashMap::from([(
            entry,
            State {
                ap_offset: Some(0),
                ..State::default()
            },
        )]);
        // Process in address order. Most jumps go forward, so most states are final at first use.
        let mut work: BTreeSet<usize> = BTreeSet::from([entry]);
        let mut return_offsets: HashMap<usize, Option<i64>> = HashMap::new();
        let mut hole_changes: HashMap<usize, i64> = HashMap::new();
        let mut rounds = 0;

        while let Some(pc) = work.pop_first() {
            rounds += 1;
            if rounds > MAX_FUNCTION_ROUNDS {
                return Err(VmResourcesError::FunctionTooLarge(entry));
            }
            if *self.owners.entry(pc).or_insert(entry) != entry {
                return Err(VmResourcesError::SharedCode(pc));
            }
            let (state, holes) = self.apply(pc, states[&pc].clone())?;
            hole_changes.insert(pc, holes);
            if self.instruction(pc)?.ret {
                return_offsets.insert(pc, state.ap_offset);
            }
            for target in self.successors(pc)? {
                let joined = match states.get(&target) {
                    Some(old) => state.clone().join(old),
                    None => state.clone(),
                };
                if states.get(&target) != Some(&joined) {
                    states.insert(target, joined);
                    work.insert(target);
                }
            }
        }

        let mut offsets = return_offsets.values();
        let change = match offsets.next() {
            Some(first) if offsets.all(|other| other == first) => *first,
            _ => None,
        };
        self.in_progress.remove(&entry);
        self.ap_changes.insert(entry, change);
        self.hole_changes.extend(hole_changes);
        Ok(change)
    }

    /// Return true when the statement `index` jumps through a table.
    fn has_jump_table(&mut self, index: usize) -> Result<bool, VmResourcesError> {
        let (mut pc, end) = (self.statements[index].start, self.statements[index].end);
        while pc < end {
            let instruction = self.instruction(pc)?;
            if instruction.jump_rel && !instruction.has_imm && !instruction.call && !instruction.jnz
            {
                return Ok(true);
            }
            pc += instruction.size;
        }
        Ok(false)
    }

    /// Collect the costs of each exit of the statement `index`.
    ///
    /// The key is the offset of the exit. `None` is the key of a `ret` exit.
    fn statement_costs(
        &mut self,
        index: usize,
    ) -> Result<HashMap<Option<usize>, BTreeSet<Cost>>, VmResourcesError> {
        let (start, end) = (self.statements[index].start, self.statements[index].end);
        let mut exits: HashMap<Option<usize>, BTreeSet<Cost>> = HashMap::new();
        let mut seen: HashSet<(usize, Cost)> = HashSet::new();
        let mut work = vec![(start, Cost { steps: 0, holes: 0 })];
        while let Some((pc, cost)) = work.pop() {
            if !(start..end).contains(&pc) {
                exits.entry(Some(pc)).or_default().insert(cost);
                continue;
            }
            if !seen.insert((pc, cost)) {
                continue;
            }
            let instruction = self.instruction(pc)?;
            // Code that no function reaches has no hole change. It never executes.
            let Some(holes) = self.hole_changes.get(&pc).copied() else {
                continue;
            };
            let mut cost = Cost {
                steps: cost.steps + 1,
                holes: cost.holes + holes,
            };
            if instruction.call {
                let callee = Self::jump_target(pc, instruction.imm)?;
                // A Sierra function counts its own instructions. The runtime counts a runtime
                // helper.
                if !self.function_entries.contains(&callee) && !self.is_runtime_helper(callee) {
                    if !self.instruction(callee)?.ret {
                        return Err(VmResourcesError::UnsupportedHelper(index));
                    }
                    // The helper is a single `ret`. The compiler calls it to read `pc`.
                    cost.steps += 1;
                }
            }
            if instruction.ret {
                exits.entry(None).or_default().insert(cost);
            }
            for target in self.successors(pc)? {
                work.push((target, cost));
            }
        }
        Ok(exits)
    }
}

/// Suffix of the name of every syscall libfunc.
const SYSCALL_SUFFIX: &str = "_syscall";
/// Name of the type of the syscall pointer. The pointer is a computed value, not a result cell.
const SYSTEM_TYPE: &str = "System";

/// One cell of one syscall result: (statement, branch, result index, cell index).
type ResponseCell = (usize, usize, usize, i64);

/// Cells of a variable. `None` is a cell that is not a syscall result cell.
type VariableCells = Vec<Option<ResponseCell>>;

/// State of the syscall results before one statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ResponseState {
    /// Result cells that each variable refers to. A variable with no result cell is absent.
    variables: BTreeMap<u64, VariableCells>,
    /// Result cells that no statement stored on any path.
    unread: BTreeSet<ResponseCell>,
    /// Result cells that a statement stored on some paths only.
    differs: BTreeSet<ResponseCell>,
}

impl ResponseState {
    fn join(&self, other: &ResponseState) -> ResponseState {
        let mut differs: BTreeSet<ResponseCell> =
            self.differs.union(&other.differs).copied().collect();
        differs.extend(self.unread.symmetric_difference(&other.unread));
        let mut variables = BTreeMap::new();
        for (variable, cells) in &self.variables {
            match other.variables.get(variable) {
                Some(other_cells) if other_cells == cells => {
                    variables.insert(*variable, cells.clone());
                }
                // The variable refers to different cells on the two paths.
                Some(other_cells) => differs.extend(cells.iter().chain(other_cells).flatten()),
                None => {}
            }
        }
        ResponseState {
            variables,
            unread: self.unread.intersection(&other.unread).copied().collect(),
            differs,
        }
    }
}

/// How a libfunc treats an argument that refers to a syscall result.
enum ResponseUse {
    /// The libfunc reads the cells of the result.
    Store,
    /// The libfunc forgets the argument.
    Drop,
    /// Each output refers to the cells of the argument. No cell is read.
    Copy,
    /// The output holds the cells of the arguments in order. No cell is read. The vector holds
    /// the cell count of each argument.
    Construct(Vec<i64>),
    /// The outputs split the cells of the argument. No cell is read. The vector holds the cell
    /// count of each output.
    Deconstruct(Vec<i64>),
    /// The libfunc is a syscall. Its outputs are new results. The vector holds the cell count of
    /// each output of each branch. `None` is an output that is not a result.
    Syscall(Vec<Vec<Option<i64>>>),
    /// The libfunc does not accept a reference to a result that is not stored.
    Other,
}

/// Analysis of the holes that syscall results leave in the syscall segment.
struct ResponseAnalysis<'a> {
    program: &'a Program,
    uses: Vec<ResponseUse>,
    has_syscall: bool,
}

impl<'a> ResponseAnalysis<'a> {
    fn new(program: &'a Program) -> Result<Self, VmResourcesError> {
        let registry = ProgramRegistry::<CoreType, CoreLibfunc>::new(program)
            .map_err(|error| VmResourcesError::Registry(error.to_string()))?;
        let type_sizes = get_type_size_map(program, &registry)
            .map_err(|error| VmResourcesError::Registry(error.to_string()))?;
        let libfunc_names: HashMap<_, _> = program
            .libfunc_declarations
            .iter()
            .map(|declaration| (&declaration.id, declaration.long_id.generic_id.0.as_str()))
            .collect();
        let system_types: HashSet<_> = program
            .type_declarations
            .iter()
            .filter(|declaration| declaration.long_id.generic_id.0 == SYSTEM_TYPE)
            .map(|declaration| &declaration.id)
            .collect();
        let size = |ty| {
            type_sizes
                .get(ty)
                .map(|cells| i64::from(*cells))
                .ok_or(VmResourcesError::MalformedInput)
        };

        let mut uses = Vec::with_capacity(program.statements.len());
        let mut has_syscall = false;
        for statement in &program.statements {
            let Statement::Invocation(invocation) = statement else {
                uses.push(ResponseUse::Other);
                continue;
            };
            let name = *libfunc_names
                .get(&invocation.libfunc_id)
                .ok_or(VmResourcesError::MalformedInput)?;
            let libfunc = || {
                registry
                    .get_libfunc(&invocation.libfunc_id)
                    .map_err(|error| VmResourcesError::Registry(error.to_string()))
            };
            uses.push(match name {
                "store_temp" | "store_local" => ResponseUse::Store,
                "drop" => ResponseUse::Drop,
                "dup" | "rename" | "snapshot_take" | "enum_init" => ResponseUse::Copy,
                // The compiler emits no code for these casts. The result is the same cell.
                "class_hash_to_felt252"
                | "contract_address_to_felt252"
                | "storage_address_to_felt252" => ResponseUse::Copy,
                "struct_construct" => ResponseUse::Construct(
                    libfunc()?
                        .param_signatures()
                        .iter()
                        .map(|param| size(&param.ty))
                        .collect::<Result<_, _>>()?,
                ),
                "struct_deconstruct" | "struct_snapshot_deconstruct" => ResponseUse::Deconstruct(
                    libfunc()?
                        .branch_signatures()
                        .first()
                        .ok_or(VmResourcesError::MalformedInput)?
                        .vars
                        .iter()
                        .map(|variable| size(&variable.ty))
                        .collect::<Result<_, _>>()?,
                ),
                name if name.ends_with(SYSCALL_SUFFIX) => {
                    has_syscall = true;
                    ResponseUse::Syscall(
                        libfunc()?
                            .branch_signatures()
                            .iter()
                            .map(|signature| {
                                signature
                                    .vars
                                    .iter()
                                    .map(|variable| {
                                        if system_types.contains(&variable.ty) {
                                            Ok(None)
                                        } else {
                                            size(&variable.ty).map(Some)
                                        }
                                    })
                                    .collect::<Result<_, _>>()
                            })
                            .collect::<Result<_, _>>()?,
                    )
                }
                _ => ResponseUse::Other,
            });
        }
        Ok(Self {
            program,
            uses,
            has_syscall,
        })
    }

    /// Apply branch `branch` of statement `index` to `state`. Return the new state and the hole
    /// change.
    fn apply(
        &self,
        index: usize,
        branch: usize,
        mut state: ResponseState,
    ) -> Result<(ResponseState, i64), VmResourcesError> {
        let Statement::Invocation(invocation) = &self.program.statements[index] else {
            return Ok((state, 0));
        };
        let results = &invocation.branches[branch].results;
        let mut holes = 0;
        let arguments: Vec<Option<VariableCells>> = invocation
            .args
            .iter()
            .map(|argument| state.variables.remove(&argument.id))
            .collect();
        let set = |state: &mut ResponseState, variable: u64, cells: VariableCells| {
            if cells.iter().any(Option::is_some) {
                state.variables.insert(variable, cells);
            }
        };
        match &self.uses[index] {
            ResponseUse::Drop => {}
            ResponseUse::Copy => {
                if let Some(cells) = arguments.into_iter().flatten().next() {
                    for result in results {
                        set(&mut state, result.id, cells.clone());
                    }
                }
            }
            ResponseUse::Construct(sizes) => {
                let cells = arguments
                    .into_iter()
                    .zip(sizes)
                    .flat_map(|(cells, size)| cells.unwrap_or_else(|| vec![None; *size as usize]))
                    .collect();
                if let Some(result) = results.first() {
                    set(&mut state, result.id, cells);
                }
            }
            ResponseUse::Deconstruct(sizes) => {
                if let Some(cells) = arguments.into_iter().flatten().next() {
                    let mut rest = cells.as_slice();
                    for (result, size) in results.iter().zip(sizes) {
                        let (head, tail) = rest
                            .split_at_checked(*size as usize)
                            .ok_or(VmResourcesError::UnsupportedResponseUse(index))?;
                        set(&mut state, result.id, head.to_vec());
                        rest = tail;
                    }
                }
            }
            ResponseUse::Store => {
                for cell in arguments.iter().flatten().flatten().flatten() {
                    if state.differs.contains(cell) {
                        return Err(VmResourcesError::PathDependentResponse(index));
                    }
                    if state.unread.remove(cell) {
                        holes -= 1;
                    }
                }
            }
            ResponseUse::Syscall(_) | ResponseUse::Other => {
                // These libfuncs take stored values only. The compiler stores a result before it
                // passes the result to them.
                if arguments
                    .iter()
                    .flatten()
                    .flatten()
                    .flatten()
                    .any(|cell| state.unread.contains(cell) || state.differs.contains(cell))
                {
                    return Err(VmResourcesError::UnsupportedResponseUse(index));
                }
                if let ResponseUse::Syscall(sizes) = &self.uses[index] {
                    for (result, (variable, size)) in results.iter().zip(&sizes[branch]).enumerate()
                    {
                        let Some(size) = size else { continue };
                        let cells: Vec<ResponseCell> = (0..*size)
                            .map(|cell| (index, branch, result, cell))
                            .collect();
                        holes += size;
                        state.unread.extend(&cells);
                        set(
                            &mut state,
                            variable.id,
                            cells.into_iter().map(Some).collect(),
                        );
                    }
                }
            }
        }
        Ok((state, holes))
    }

    /// Compute the hole change of each branch of each statement.
    fn run(&self) -> Result<Vec<Vec<i64>>, VmResourcesError> {
        let statements = &self.program.statements;
        let mut changes: Vec<Vec<i64>> = statements
            .iter()
            .map(|statement| match statement {
                Statement::Invocation(invocation) => vec![0; invocation.branches.len()],
                Statement::Return(_) => vec![0],
            })
            .collect();
        // A program with no syscall has no result cell.
        if !self.has_syscall {
            return Ok(changes);
        }
        for function in &self.program.funcs {
            let entry = function.entry_point.0;
            let mut states: HashMap<usize, ResponseState> =
                HashMap::from([(entry, ResponseState::default())]);
            let mut work: BTreeSet<usize> = BTreeSet::from([entry]);
            while let Some(index) = work.pop_first() {
                let Some(Statement::Invocation(invocation)) = statements.get(index) else {
                    continue;
                };
                for (branch, info) in invocation.branches.iter().enumerate() {
                    let (state, holes) = self.apply(index, branch, states[&index].clone())?;
                    changes[index][branch] = holes;
                    let target = match &info.target {
                        BranchTarget::Fallthrough => index + 1,
                        BranchTarget::Statement(target) => target.0,
                    };
                    let joined = match states.get(&target) {
                        Some(old) => state.join(old),
                        None => state,
                    };
                    if states.get(&target) != Some(&joined) {
                        states.insert(target, joined);
                        work.insert(target);
                    }
                }
            }
        }
        Ok(changes)
    }
}

impl VmResourceTable {
    /// Build the table of a program.
    ///
    /// ## Arguments
    ///
    /// - `program`: the Sierra program of the contract.
    /// - `bytecode`: the CASM code that the VM executes for this program.
    /// - `statement_offsets`: the start and end offset in `bytecode` of each Sierra statement.
    ///
    /// The table is valid only for this exact `bytecode`. Take it from the same compilation that
    /// produces the CASM class of the contract.
    pub fn build(
        program: &Program,
        bytecode: &[BigUint],
        statement_offsets: &[(usize, usize)],
    ) -> Result<Self, VmResourcesError> {
        let mut analysis = StackAnalysis::new(program, bytecode, statement_offsets)?;
        let mut entries: Vec<usize> = analysis.function_entries.iter().copied().collect();
        entries.sort_unstable();
        for entry in entries {
            analysis.function(entry)?;
        }

        let response_holes = ResponseAnalysis::new(program)?.run()?;

        let mut exits = Vec::with_capacity(analysis.statements.len());
        for (index, response_holes) in response_holes.iter().enumerate() {
            let costs = analysis.statement_costs(index)?;
            let sorted = |key: Option<usize>| -> Vec<Cost> {
                costs
                    .get(&key)
                    .map(|set| set.iter().copied().collect())
                    .unwrap_or_default()
            };
            let statement = &analysis.statements[index];
            let mut branches: Vec<Vec<Cost>> = if statement.is_return {
                vec![sorted(None)]
            } else {
                statement
                    .targets
                    .iter()
                    .map(|target| sorted(Some(analysis.statements[*target].start)))
                    .collect()
            };
            // A jump table reaches the first branch directly and each other branch through one
            // row. The row targets do not tell the two forms apart when a branch target has no
            // code, so select by the branch position.
            if analysis.has_jump_table(index)? {
                for (branch, costs) in branches.iter_mut().enumerate() {
                    let kept = if branch == 0 {
                        costs.first()
                    } else {
                        costs.last()
                    };
                    *costs = kept.copied().into_iter().collect();
                }
            }
            for (costs, holes) in branches.iter_mut().zip(response_holes) {
                costs.iter_mut().for_each(|cost| cost.holes += holes);
            }
            exits.push(branches);
        }
        Ok(Self { exits })
    }

    /// Build the table of a contract class. The function compiles the class to CASM.
    ///
    /// The result is valid only when the VM executes the CASM of the same compiler version.
    pub fn from_contract_class(class: &ContractClass) -> Result<Self, VmResourcesError> {
        let invalid = |error: &dyn std::fmt::Display| VmResourcesError::Registry(error.to_string());
        let extracted = class
            .extract_sierra_program(false)
            .map_err(|e| invalid(&e))?;
        let program = extracted.program.clone();
        let (casm, debug_info) = CasmContractClass::from_contract_class_with_debug_info(
            class.clone(),
            extracted,
            false,
            usize::MAX,
        )
        .map_err(|e| invalid(&e))?;
        let bytecode: Vec<BigUint> = casm.bytecode.into_iter().map(|word| word.value).collect();
        let offsets: Vec<(usize, usize)> = debug_info
            .sierra_statement_info
            .iter()
            .map(|info| (info.start_offset, info.end_offset))
            .collect();
        Self::build(&program, &bytecode, &offsets)
    }

    /// Hole change of each instruction, by offset. For the validation against VM traces.
    #[doc(hidden)]
    pub fn instruction_hole_changes(
        program: &Program,
        bytecode: &[BigUint],
        statement_offsets: &[(usize, usize)],
    ) -> Result<HashMap<usize, i64>, VmResourcesError> {
        let mut analysis = StackAnalysis::new(program, bytecode, statement_offsets)?;
        let mut entries: Vec<usize> = analysis.function_entries.iter().copied().collect();
        entries.sort_unstable();
        for entry in entries {
            analysis.function(entry)?;
        }
        Ok(analysis.hole_changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairo_lang_sierra::ProgramParser;

    /// `ap += 3`.
    const AP_ADD_3: [u64; 2] = [0x0407_8001_7fff_7fff, 3];
    /// `[ap] = 5, ap++`.
    const WRITE_AND_ADVANCE: [u64; 2] = [0x4806_8001_7fff_8000, 5];
    /// `[ap - 1] = 7`.
    const WRITE_BELOW_AP: [u64; 2] = [0x4006_8001_7fff_7fff, 7];
    /// `[fp - 1] = [fp - 1] + 1`.
    const FAIL: [u64; 2] = [0x4027_8001_7fff_7fff, 1];

    /// A program with three statements. The analysis reads only its shape.
    fn program() -> Program {
        ProgramParser::new()
            .parse(
                "type felt252 = felt252;
                libfunc felt252_const<1> = felt252_const<1>;
                libfunc store_temp<felt252> = store_temp<felt252>;
                felt252_const<1>() -> ([0]);
                store_temp<felt252>([0]) -> ([0]);
                return([0]);
                test@0() -> (felt252);",
            )
            .expect("the test program is valid")
    }

    fn words(parts: &[&[u64]]) -> Vec<BigUint> {
        parts
            .iter()
            .flat_map(|part| part.iter().map(|word| BigUint::from(*word)))
            .collect()
    }

    fn fixed(table: &VmResourceTable, statement: usize) -> Cost {
        let costs = &table.exits[statement][0];
        assert_eq!(costs.len(), 1, "statement {statement} has costs {costs:?}");
        costs[0]
    }

    #[test]
    fn skipped_cells_are_holes() {
        let bytecode = words(&[&AP_ADD_3, &WRITE_AND_ADVANCE, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert_eq!(fixed(&table, 0), Cost { steps: 1, holes: 3 });
        assert_eq!(fixed(&table, 1), Cost { steps: 1, holes: 0 });
        assert_eq!(fixed(&table, 2), Cost { steps: 1, holes: 0 });
    }

    #[test]
    fn late_access_fills_a_hole() {
        let bytecode = words(&[&AP_ADD_3, &WRITE_BELOW_AP, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert_eq!(fixed(&table, 0), Cost { steps: 1, holes: 3 });
        assert_eq!(
            fixed(&table, 1),
            Cost {
                steps: 1,
                holes: -1
            }
        );
    }

    #[test]
    fn code_after_a_failure_is_not_reached() {
        let bytecode = words(&[&AP_ADD_3, &FAIL, &[RET_INSTRUCTION]]);
        let table = VmResourceTable::build(&program(), &bytecode, &[(0, 2), (2, 4), (4, 5)])
            .expect("the code is supported");
        assert!(
            table.exits[1][0].is_empty(),
            "the failure has no exit: {:?}",
            table.exits[1]
        );
        assert!(
            table.exits[2][0].is_empty(),
            "the return is not reached: {:?}",
            table.exits[2]
        );
    }

    #[test]
    fn wrong_offsets_are_rejected() {
        let bytecode = words(&[&[RET_INSTRUCTION]]);
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 1)]),
            Err(VmResourcesError::MalformedInput)
        );
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 0), (0, 0), (0, 9)]),
            Err(VmResourcesError::MalformedInput)
        );
    }

    #[test]
    fn unknown_opcode_extensions_are_rejected() {
        let bytecode = vec![
            BigUint::from((MAX_OPCODE_EXTENSION + 1) << OPCODE_EXTENSION_SHIFT),
            BigUint::from(RET_INSTRUCTION),
        ];
        assert_eq!(
            VmResourceTable::build(&program(), &bytecode, &[(0, 0), (0, 1), (1, 2)]),
            Err(VmResourcesError::UnsupportedInstruction(0))
        );
    }
}
