//! # Stack analysis
//!
//! Decode the CASM code and compute, for each instruction, the change of the memory hole count
//! of the stack segment. Then collect the cost of each exit of each Sierra statement.

use super::{Cost, VmResourcesError};
use cairo_lang_sierra::program::{BranchTarget, Program, Statement};
use num_bigint::BigUint;
use num_traits::{Num, ToPrimitive};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Bias of the three 16-bit offsets of an instruction.
const OFFSET_BIAS: i64 = 1 << 15;
/// Bit position of the first flag in an instruction word.
const FLAGS_SHIFT: u32 = 48;
/// The `ret` instruction. Blockifier appends one `ret` after the program.
pub(super) const RET_INSTRUCTION: u64 = 0x208b_7fff_7fff_7ffe;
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
pub(super) const OPCODE_EXTENSION_SHIFT: u32 = 63;
/// Largest opcode extension that the VM decodes. The extensions are Blake, Blake with
/// finalization, and QM31.
pub(super) const MAX_OPCODE_EXTENSION: u128 = 3;
/// Libfunc whose helper code has a cost that depends on the dictionary. The runtime counts the
/// helper code, see `dict_squash_vm_cost` in the runtime.
const DICT_SQUASH: &str = "felt252_dict_squash";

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
pub(super) struct StackAnalysis<'a> {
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

    /// Analyse every Sierra function of `program`.
    ///
    /// `statement_offsets` holds the start and end offset in `bytecode` of each statement.
    pub(super) fn run(
        program: &Program,
        bytecode: &'a [BigUint],
        statement_offsets: &[(usize, usize)],
    ) -> Result<Self, VmResourcesError> {
        let mut analysis = Self::new(program, bytecode, statement_offsets)?;
        let mut entries: Vec<usize> = analysis.function_entries.iter().copied().collect();
        entries.sort_unstable();
        for entry in entries {
            analysis.function(entry)?;
        }
        Ok(analysis)
    }

    /// Return the possible costs of each exit of each statement, in ascending order.
    pub(super) fn exit_costs(&mut self) -> Result<Vec<Vec<Vec<Cost>>>, VmResourcesError> {
        let mut exits = Vec::with_capacity(self.statements.len());
        for index in 0..self.statements.len() {
            let costs = self.statement_costs(index)?;
            let sorted = |key: Option<usize>| -> Vec<Cost> {
                costs
                    .get(&key)
                    .map(|set| set.iter().copied().collect())
                    .unwrap_or_default()
            };
            let statement = &self.statements[index];
            let mut branches: Vec<Vec<Cost>> = if statement.is_return {
                vec![sorted(None)]
            } else {
                statement
                    .targets
                    .iter()
                    .map(|target| sorted(Some(self.statements[*target].start)))
                    .collect()
            };
            // A jump table reaches the first branch directly and each other branch through one
            // row. The row targets do not tell the two forms apart when a branch target has no
            // code, so select by the branch position.
            if self.has_jump_table(index)? {
                for (branch, costs) in branches.iter_mut().enumerate() {
                    let kept = if branch == 0 {
                        costs.first()
                    } else {
                        costs.last()
                    };
                    *costs = kept.copied().into_iter().collect();
                }
            }
            exits.push(branches);
        }
        Ok(exits)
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
