#[starknet::contract]
mod DictSquash {
    #[storage]
    struct Storage {}

    use dict::Felt252DictTrait;

    /// Writes each key of `keys` to a dictionary, then squashes the dictionary.
    #[external(v0)]
    fn squash_keys(self: @ContractState, keys: Array<felt252>) -> felt252 {
        let mut dict: Felt252Dict<felt252> = Default::default();
        let mut accesses = 0;
        for key in keys {
            dict.insert(key, 1);
            accesses += 1;
        }
        dict.squash();
        accesses
    }
}
