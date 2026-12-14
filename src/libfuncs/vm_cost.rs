//! # VM cost emission
//!
//! A contract that is compiled with a [`VmResourceTable`] adds the VM cost of each statement exit
//! at run time. This module builds the MLIR code that adds the cost.
//!
//! ## Fixed and selected costs
//!
//! Most exits have one cost, and the code adds two constants. An exit with several possible
//! costs needs the libfunc to select one of them from its operands. The libfunc calls one of the
//! `set_vm_cost_*` methods of [`LibfuncHelper`] before it branches. If the libfunc selects
//! nothing, the compilation fails with [`VmResourcesError::VariableCost`]. The contract then has
//! no counters and never reports a wrong cost.

use super::LibfuncHelper;
use crate::{
    error::{Error, Result},
    metadata::{
        runtime_bindings::RuntimeBindingsMeta,
        vm_resources::{Cost, VmResourceTable, VmResourcesError},
        MetadataStorage,
    },
};
use melior::{
    dialect::arith::{self, CmpiPredicate},
    helpers::{ArithBlockExt, BuiltinBlockExt},
    ir::{r#type::IntegerType, Block, Location, Module, Value, ValueLike},
    Context,
};
use std::{cell::RefCell, collections::HashMap};

/// Bit width of the two arguments of `cairo_native__vm_resources_add`.
pub const VM_COST_BITS: u32 = 64;

/// VM resource cost of one statement, and the means to add it at run time.
pub struct VmCostEmitter<'ctx, 'this> {
    /// MLIR context of the module.
    context: &'ctx Context,
    /// Possible costs of each exit of the statement, in ascending order.
    exits: Vec<Vec<Cost>>,
    /// Index of the statement, for error reports.
    statement: usize,
    /// Position of the cost that each exit takes. Only for an exit with more than one cost.
    indexes: RefCell<HashMap<usize, Value<'ctx, 'this>>>,
}

impl<'ctx, 'this> VmCostEmitter<'ctx, 'this> {
    /// Return the emitter of the statement `statement`.
    ///
    /// Return `None` when the contract has no VM resource table or when no exit of the statement
    /// has a cost. Otherwise the function declares the runtime function that adds a cost.
    pub fn new(
        context: &'ctx Context,
        module: &Module,
        metadata: &mut MetadataStorage,
        statement: usize,
        location: Location<'ctx>,
    ) -> Result<Option<Self>> {
        let Some(exits) = metadata
            .get::<VmResourceTable>()
            .map(|table| table.exits[statement].clone())
        else {
            return Ok(None);
        };
        if exits.iter().flatten().all(|cost| *cost == Cost::default()) {
            return Ok(None);
        }
        metadata
            .get_mut::<RuntimeBindingsMeta>()
            .ok_or(Error::MissingMetadata)?
            .declare_vm_resources_add(context, module, location)?;
        Ok(Some(Self {
            context,
            exits,
            statement,
            indexes: RefCell::default(),
        }))
    }

    /// Add the cost of exit `branch` in `block`.
    pub fn emit(
        &self,
        block: &'this Block<'ctx>,
        branch: usize,
        location: Location<'ctx>,
    ) -> Result<()> {
        match self.exit_cost(block, branch, location)? {
            Some(cost) => self.add(block, cost, location),
            None => Ok(()),
        }
    }

    /// Add the cost of exit `branches[0]` when `condition` holds, and of exit `branches[1]`
    /// otherwise.
    fn emit_selected(
        &self,
        block: &'this Block<'ctx>,
        condition: Value<'ctx, 'this>,
        branches: [usize; 2],
        location: Location<'ctx>,
    ) -> Result<()> {
        let costs = [
            self.exit_cost(block, branches[0], location)?,
            self.exit_cost(block, branches[1], location)?,
        ];
        if costs.iter().all(Option::is_none) {
            return Ok(());
        }
        let zero = block.const_int(self.context, location, 0, VM_COST_BITS)?;
        let [if_true, if_false] = costs.map(|cost| cost.unwrap_or([zero, zero]));
        let select = |index: usize| {
            block.append_op_result(arith::select(
                condition,
                if_true[index],
                if_false[index],
                location,
            ))
        };
        self.add(block, [select(0)?, select(1)?], location)
    }

    /// Build the step count and the hole change of exit `branch`. Return `None` when the exit has
    /// no cost.
    fn exit_cost(
        &self,
        block: &'this Block<'ctx>,
        branch: usize,
        location: Location<'ctx>,
    ) -> Result<Option<[Value<'ctx, 'this>; 2]>> {
        let constants = |cost: &Cost| -> Result<[Value<'ctx, 'this>; 2]> {
            Ok([
                block.const_int(self.context, location, cost.steps, VM_COST_BITS)?,
                block.const_int(self.context, location, cost.holes, VM_COST_BITS)?,
            ])
        };
        match self.exits[branch].as_slice() {
            // No path reaches the exit.
            [] => Ok(None),
            [cost] if *cost == Cost::default() => Ok(None),
            [cost] => Ok(Some(constants(cost)?)),
            [first, rest @ ..] => {
                let index = *self
                    .indexes
                    .borrow()
                    .get(&branch)
                    .ok_or(VmResourcesError::VariableCost(self.statement))?;
                let mut selected = constants(first)?;
                for (position, cost) in rest.iter().enumerate() {
                    let position =
                        block.const_int(self.context, location, position + 1, VM_COST_BITS)?;
                    let is_selected =
                        block.cmpi(self.context, CmpiPredicate::Eq, index, position, location)?;
                    for (selected, constant) in selected.iter_mut().zip(constants(cost)?) {
                        *selected = block.append_op_result(arith::select(
                            is_selected,
                            constant,
                            *selected,
                            location,
                        ))?;
                    }
                }
                Ok(Some(selected))
            }
        }
    }

    /// Call the runtime function that adds `cost` to the VM resources of the contract call.
    fn add(
        &self,
        block: &'this Block<'ctx>,
        cost: [Value<'ctx, 'this>; 2],
        location: Location<'ctx>,
    ) -> Result<()> {
        RuntimeBindingsMeta::build_vm_resources_add(self.context, block, cost, location)
    }
}

impl<'ctx, 'this> LibfuncHelper<'ctx, 'this>
where
    'this: 'ctx,
{
    /// Add the cost of exit `branch` in `block`. The function does nothing without a table.
    pub(super) fn emit_vm_cost(
        &self,
        block: &'this Block<'ctx>,
        branch: usize,
        location: Location<'ctx>,
    ) -> Result<()> {
        match &self.vm_costs {
            Some(emitter) => emitter.emit(block, branch, location),
            None => Ok(()),
        }
    }

    /// Add the cost of exit `branches[0]` when `condition` holds, and of exit `branches[1]`
    /// otherwise. The function does nothing without a table.
    pub(super) fn emit_selected_vm_cost(
        &self,
        block: &'this Block<'ctx>,
        condition: Value<'ctx, 'this>,
        branches: [usize; 2],
        location: Location<'ctx>,
    ) -> Result<()> {
        match &self.vm_costs {
            Some(emitter) => emitter.emit_selected(block, condition, branches, location),
            None => Ok(()),
        }
    }

    /// Return the possible costs of exit `branch` when the libfunc must select one of them.
    ///
    /// The libfunc then calls [`set_vm_cost_index`](Self::set_vm_cost_index) before it branches.
    pub fn vm_cost_choices(&self, branch: usize) -> Option<&[Cost]> {
        let costs = self.vm_costs.as_ref()?.exits.get(branch)?;
        (costs.len() > 1).then_some(costs.as_slice())
    }

    /// Select the cost of exit `branch`. `index` is a 64-bit integer: the position of the cost in
    /// the ascending list that [`vm_cost_choices`](Self::vm_cost_choices) returns.
    pub fn set_vm_cost_index(&self, branch: usize, index: Value<'ctx, 'this>) {
        if let Some(emitter) = &self.vm_costs {
            emitter.indexes.borrow_mut().insert(branch, index);
        }
    }

    /// Return the position of `cost` among the possible costs of exit `branch`.
    ///
    /// Return `None` when the exit has one cost, so the libfunc selects nothing. If the exit has
    /// several costs and none is equal to `cost`, the CASM code is not the expected one and the
    /// function returns [`VmResourcesError::VariableCost`].
    pub fn vm_cost_position(&self, branch: usize, cost: Cost) -> Result<Option<u64>> {
        let (Some(emitter), Some(choices)) = (&self.vm_costs, self.vm_cost_choices(branch)) else {
            return Ok(None);
        };
        match choices.iter().position(|choice| *choice == cost) {
            Some(position) => Ok(Some(position as u64)),
            None => Err(VmResourcesError::VariableCost(emitter.statement))?,
        }
    }

    /// Select the cost of exit `branch` from conditions. Condition `i` is one bit of the position:
    /// it adds `2^i` when it holds. The function does nothing when the exit has one cost.
    ///
    /// The conditions come from the CASM code of the libfunc. If the exit does not have one cost
    /// for each combination of the conditions, the CASM code is not the expected one and the
    /// function returns [`VmResourcesError::VariableCost`].
    pub fn set_vm_cost_bits(
        &self,
        context: &'ctx Context,
        block: &'this Block<'ctx>,
        branch: usize,
        conditions: &[Value<'ctx, 'this>],
        location: Location<'ctx>,
    ) -> Result<()> {
        let (Some(emitter), Some(choices)) = (&self.vm_costs, self.vm_cost_choices(branch)) else {
            return Ok(());
        };
        if choices.len() != 1 << conditions.len() {
            Err(VmResourcesError::VariableCost(emitter.statement))?;
        }
        let ty = IntegerType::new(context, VM_COST_BITS).into();
        let mut index = block.const_int(context, location, 0, VM_COST_BITS)?;
        for (bit, condition) in conditions.iter().enumerate() {
            let condition = block.extui(*condition, ty, location)?;
            let shift = block.const_int(context, location, bit, VM_COST_BITS)?;
            let condition = block.append_op_result(arith::shli(condition, shift, location))?;
            index = block.append_op_result(arith::ori(index, condition, location))?;
        }
        self.set_vm_cost_index(branch, index);
        Ok(())
    }

    /// Select the cost of exit `branch` of a division of a wide integer by a `u256`.
    ///
    /// The values are the 128-bit limbs that the CASM code tests: the most significant limb of
    /// the quotient, the two limbs of the divisor and the most significant limb of the remainder.
    ///
    /// ## Rule
    ///
    /// - The CASM code takes one more step when the top quotient limb is not zero and is not
    ///   less than the low divisor limb.
    /// - The CASM code takes more steps and leaves fewer holes when the high divisor limb is
    ///   equal to the high remainder limb.
    pub fn set_vm_cost_of_wide_division(
        &self,
        context: &'ctx Context,
        block: &'this Block<'ctx>,
        branch: usize,
        [quotient_top, divisor_lo, divisor_hi, remainder_hi]: [Value<'ctx, 'this>; 4],
        location: Location<'ctx>,
    ) -> Result<()> {
        if self.vm_cost_choices(branch).is_none() {
            return Ok(());
        }
        let zero = block.const_int_from_type(context, location, 0, quotient_top.r#type())?;
        let is_not_zero = block.cmpi(context, CmpiPredicate::Ne, quotient_top, zero, location)?;
        let is_not_less = block.cmpi(
            context,
            CmpiPredicate::Uge,
            quotient_top,
            divisor_lo,
            location,
        )?;
        let extra_step = block.append_op_result(arith::andi(is_not_zero, is_not_less, location))?;
        let high_is_equal = block.cmpi(
            context,
            CmpiPredicate::Eq,
            divisor_hi,
            remainder_hi,
            location,
        )?;
        self.set_vm_cost_bits(
            context,
            block,
            branch,
            &[extra_step, high_is_equal],
            location,
        )
    }
}
