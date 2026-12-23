use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};

/// Assigns every weighted package to one of at most `max_shards` shards.
///
/// Longest-processing-time-first scheduling: the heaviest remaining package
/// goes to the lightest shard, with ties broken by package name and shard
/// number, so the result depends only on the declared weights.
pub(crate) fn assign<'a>(
    weights: &BTreeMap<&'a str, u32>,
    max_shards: usize,
) -> BTreeMap<&'a str, usize> {
    let mut heaviest_first = weights
        .iter()
        .map(|(package, weight)| (Reverse(*weight), *package))
        .collect::<Vec<_>>();
    heaviest_first.sort_unstable();

    let mut lightest_shard = (0..max_shards)
        .map(|shard| Reverse((0_u64, shard)))
        .collect::<BinaryHeap<_>>();
    let mut assignment = BTreeMap::new();
    for (Reverse(weight), package) in heaviest_first {
        let Some(Reverse((load, shard))) = lightest_shard.pop() else {
            break;
        };
        assignment.insert(package, shard);
        lightest_shard.push(Reverse((load + u64::from(weight), shard)));
    }
    assignment
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::assign;

    #[test]
    fn heaviest_package_gets_its_own_shard_and_the_rest_balance() {
        let weights = BTreeMap::from([("api", 5), ("core", 1), ("engine", 4), ("sdk", 12)]);

        assert_eq!(
            assign(&weights, 2),
            BTreeMap::from([("api", 1), ("core", 1), ("engine", 1), ("sdk", 0)])
        );
        assert_eq!(
            assign(&weights, 3),
            BTreeMap::from([("api", 1), ("core", 2), ("engine", 2), ("sdk", 0)])
        );
    }

    #[test]
    fn equal_weights_spread_in_name_order_without_empty_shards() {
        let weights = BTreeMap::from([("a", 1), ("b", 1), ("c", 1), ("d", 1)]);

        assert_eq!(
            assign(&weights, 3),
            BTreeMap::from([("a", 0), ("b", 1), ("c", 2), ("d", 0)])
        );
    }

    #[test]
    fn more_shards_than_packages_leaves_the_extra_shards_unused() {
        let weights = BTreeMap::from([("a", 1), ("b", 2)]);

        assert_eq!(assign(&weights, 8), BTreeMap::from([("a", 1), ("b", 0)]));
    }
}
