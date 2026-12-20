//! R-Tree backed parameter list for climate-based biome lookup.
//!
//! Implements vanilla's `Climate.ParameterList` with a flattened R-Tree for
//! cache-efficient nearest-neighbor search. The tree is built once at startup
//! using vanilla's algorithm, then flattened into a BFS-ordered contiguous
//! array where children of the same parent occupy adjacent indices.

// Vanilla uses `(a + b) / 2` (integer division, truncates toward zero) for midpoints.
// `i64::midpoint` rounds differently for negative odd sums, so we can't use it.
#![expect(
    clippy::manual_midpoint,
    reason = "must match vanilla's truncate-toward-zero behavior"
)]

use std::cmp::Ordering;

use rayon::iter::{IntoParallelIterator, ParallelIterator};

use super::PARAMETER_COUNT;
use super::types::{Parameter, ParameterPoint, TargetPoint};

/// Maximum children per tree node.
const CHILDREN_PER_NODE: usize = 19;

/// R-Tree node used during construction only. After building, the tree is
/// flattened into a `Vec<FlatNode>` for search.
enum RTreeNode {
    /// Leaf node containing a single biome entry.
    Leaf {
        parameter_space: [Parameter; PARAMETER_COUNT],
        value_index: usize,
    },
    /// Internal node with children and a bounding box.
    SubTree {
        parameter_space: [Parameter; PARAMETER_COUNT],
        children: Vec<RTreeNode>,
    },
}

impl RTreeNode {
    /// Get the parameter space (bounding box) of this node.
    const fn parameter_space(&self) -> &[Parameter; PARAMETER_COUNT] {
        match self {
            Self::Leaf {
                parameter_space, ..
            }
            | Self::SubTree {
                parameter_space, ..
            } => parameter_space,
        }
    }
}

/// Build data used during tree construction.
#[derive(Clone)]
struct BuildEntry {
    parameter_space: [Parameter; PARAMETER_COUNT],
    index: usize,
}

/// Build the bounding box for a set of child nodes.
fn build_parameter_space(children: &[RTreeNode]) -> [Parameter; PARAMETER_COUNT] {
    let mut bounds: [Option<Parameter>; PARAMETER_COUNT] = [None; PARAMETER_COUNT];
    for child in children {
        let ps = child.parameter_space();
        for d in 0..PARAMETER_COUNT {
            bounds[d] = Some(ps[d].span_with(bounds[d].as_ref()));
        }
    }
    bounds.map(|b| b.expect("bounds should be initialized"))
}

/// Calculate the cost of a bounding box (sum of range widths).
fn cost(parameter_space: &[Parameter; PARAMETER_COUNT]) -> i64 {
    let mut result = 0i64;
    for p in parameter_space {
        result += (p.max - p.min).abs();
    }
    result
}

/// Build an R-Tree from a list of entries, matching vanilla's algorithm.
fn build_tree(entries: &mut [BuildEntry]) -> RTreeNode {
    assert!(!entries.is_empty());

    if entries.len() == 1 {
        return RTreeNode::Leaf {
            parameter_space: entries[0].parameter_space,
            value_index: entries[0].index,
        };
    }

    if entries.len() <= CHILDREN_PER_NODE {
        // Sort by total magnitude of centers across all dimensions
        entries.sort_by_key(|e| {
            e.parameter_space
                .iter()
                .map(|p| ((p.min + p.max) / 2).abs())
                .sum::<i64>()
        });

        let children: Vec<RTreeNode> = entries
            .iter()
            .map(|e| RTreeNode::Leaf {
                parameter_space: e.parameter_space,
                value_index: e.index,
            })
            .collect();
        let ps = build_parameter_space(&children);
        return RTreeNode::SubTree {
            parameter_space: ps,
            children,
        };
    }

    // Try splitting along each dimension, choose minimum cost.
    // Like vanilla, save the bucketized entries when we find a better dimension.
    // This is critical because vanilla sorts `children` in-place for each dimension
    // and `bucketize()` captures a snapshot. Later sorts don't affect saved buckets.
    // Re-sorting after the loop would produce different stable-sort tie-breaking.
    let mut min_cost = i64::MAX;
    let mut best_dim = 0;
    let mut best_buckets: Option<Vec<Vec<BuildEntry>>> = None;

    for d in 0..PARAMETER_COUNT {
        sort_entries(entries, d);
        let (bucket_cost, buckets) = snapshot_buckets(entries);
        if min_cost > bucket_cost {
            min_cost = bucket_cost;
            best_dim = d;
            best_buckets = Some(buckets);
        }
    }

    // Build subtrees from the saved buckets (entries in the order sorted by best_dim)
    let buckets = best_buckets.expect("should have found at least one dimension");

    // Compute bounding box for each bucket, pair with entries for sorting
    let mut bucket_subtrees: Vec<([Parameter; PARAMETER_COUNT], Vec<BuildEntry>)> = buckets
        .into_iter()
        .map(|bucket_entries| {
            let mut bounds: [Option<Parameter>; PARAMETER_COUNT] = [None; PARAMETER_COUNT];
            for e in &bucket_entries {
                for dim in 0..PARAMETER_COUNT {
                    bounds[dim] = Some(e.parameter_space[dim].span_with(bounds[dim].as_ref()));
                }
            }
            let ps = bounds.map(|b| b.expect("bounds should be initialized"));
            (ps, bucket_entries)
        })
        .collect();

    // Sort the bucket subtrees by the best dimension (absolute=true)
    sort_bucket_subtrees(&mut bucket_subtrees, best_dim);
    // For each bucket, recursively build
    let final_children: Vec<RTreeNode> = bucket_subtrees
        .into_par_iter()
        .map(|(_, mut child_entries)| build_tree(&mut child_entries))
        .collect();

    let ps = build_parameter_space(&final_children);
    RTreeNode::SubTree {
        parameter_space: ps,
        children: final_children,
    }
}

/// Sort entries by a dimension, with tiebreaking by subsequent dimensions.
fn sort_entries(entries: &mut [BuildEntry], dimension: usize) {
    entries.sort_by(|a, b| {
        for offset in 0..PARAMETER_COUNT {
            let d = (dimension + offset) % PARAMETER_COUNT;
            let center_a = (a.parameter_space[d].min + a.parameter_space[d].max) / 2;
            let center_b = (b.parameter_space[d].min + b.parameter_space[d].max) / 2;
            let cmp = center_a.cmp(&center_b);
            if cmp != Ordering::Equal {
                return cmp;
            }
        }
        Ordering::Equal
    });
}

/// Sort bucket subtrees by a dimension (absolute=true), matching vanilla's
/// `sort(minBuckets, dimensions, minDimension, true)`.
fn sort_bucket_subtrees(
    subtrees: &mut [([Parameter; PARAMETER_COUNT], Vec<BuildEntry>)],
    dimension: usize,
) {
    subtrees.sort_by(|a, b| {
        for offset in 0..PARAMETER_COUNT {
            let d = (dimension + offset) % PARAMETER_COUNT;
            let center_a = (a.0[d].min + a.0[d].max) / 2;
            let center_b = (b.0[d].min + b.0[d].max) / 2;
            let cmp = center_a.abs().cmp(&center_b.abs());
            if cmp != Ordering::Equal {
                return cmp;
            }
        }
        Ordering::Equal
    });
}

/// Compute the expected bucket size from vanilla's formula.
fn expected_children_count(total: usize) -> usize {
    let log_base_children = ((total as f64) - 0.01).ln() / (CHILDREN_PER_NODE as f64).ln();
    (CHILDREN_PER_NODE as f64).powf(log_base_children.floor()) as usize
}

/// Snapshot the current entry order into buckets and compute total cost.
///
/// This matches vanilla's `bucketize()` which creates `SubTree` objects that
/// capture the children's current sorted order. We return cloned entries so
/// that later sorts of the original slice don't affect the saved buckets.
fn snapshot_buckets(entries: &[BuildEntry]) -> (i64, Vec<Vec<BuildEntry>>) {
    let expected = expected_children_count(entries.len());
    let mut buckets = Vec::new();
    let mut total_cost = 0i64;
    let mut start = 0;
    while start < entries.len() {
        let end = (start + expected).min(entries.len());
        let bucket = entries[start..end].to_vec();
        // Compute bounding box cost for this bucket
        let mut bounds: [Option<Parameter>; PARAMETER_COUNT] = [None; PARAMETER_COUNT];
        for e in &bucket {
            for d in 0..PARAMETER_COUNT {
                bounds[d] = Some(e.parameter_space[d].span_with(bounds[d].as_ref()));
            }
        }
        let ps = bounds.map(|b| b.expect("bounds should be initialized"));
        total_cost += cost(&ps);
        buckets.push(bucket);
        start = end;
    }
    (total_cost, buckets)
}

/// Maximum child count encodable in a compact node.
const COMPACT_MAX_CHILDREN: usize = 0x7f;
/// Maximum children-start index encodable in a compact node.
const COMPACT_MAX_NODES: usize = 1 << 24;
const LEAF_FLAG: u32 = 1 << 31;

/// Compact node for the flattened R-Tree.
///
/// Children of the same parent are stored at contiguous indices in a single
/// `Vec<FlatNode>`, enabling cache-efficient iteration during search.
/// The BFS-order layout also means that nodes accessed together during a
/// search tend to be near each other in memory. Parameter bounds fit in `i16`
/// for all vanilla climate presets, keeping each node in one 32-byte block.
struct FlatNode {
    /// Bounding box minimum values for each parameter dimension.
    mins: [i16; PARAMETER_COUNT],
    /// Bounding box maximum values for each parameter dimension.
    maxs: [i16; PARAMETER_COUNT],
    /// Leaf: `LEAF_FLAG | value_index`.
    /// Subtree: `children_start | (children_count << 24)`.
    data: u32,
}

impl FlatNode {
    /// Compute the squared distance from a target point to this node's bounding box.
    ///
    /// Returns early once the partial sum reaches `limit`, since the remaining
    /// non-negative terms can only increase it and the caller only accepts
    /// distances strictly below its current best. Depth is checked first because
    /// its range is narrow relative to the target's vertical variation, making
    /// it an effective early pruning term.
    #[inline]
    fn distance_until<const SKIP_OFFSET: bool>(
        &self,
        target: &[i64; PARAMETER_COUNT],
        limit: i64,
    ) -> i64 {
        let mut d = 0i64;
        macro_rules! add_dimension {
            ($index:expr) => {{
                let max = i64::from(self.maxs[$index]);
                let min = i64::from(self.mins[$index]);
                let di = (target[$index] - max).max(min - target[$index]).max(0);
                d += di * di;
                if d >= limit {
                    return d;
                }
            }};
        }
        add_dimension!(4); // depth
        add_dimension!(0); // temperature
        add_dimension!(3); // erosion
        add_dimension!(5); // weirdness
        add_dimension!(1); // humidity
        add_dimension!(2); // continentalness
        if !SKIP_OFFSET {
            add_dimension!(6); // offset
        }
        d
    }

    #[inline]
    const fn is_leaf(&self) -> bool {
        self.data & LEAF_FLAG != 0
    }

    #[inline]
    const fn value_index(&self) -> u32 {
        self.data & !LEAF_FLAG
    }

    #[inline]
    const fn children_start(&self) -> usize {
        (self.data & (COMPACT_MAX_NODES as u32 - 1)) as usize
    }

    #[inline]
    const fn children_count(&self) -> usize {
        (self.data >> 24) as usize
    }
}

/// Wide node used when a parameter space does not fit the compact layout.
struct WideFlatNode {
    mins: [i64; PARAMETER_COUNT],
    maxs: [i64; PARAMETER_COUNT],
    value_index: u32,
    children_start: u32,
    children_count: u8,
}

impl WideFlatNode {
    #[inline]
    fn distance(&self, target: &[i64; PARAMETER_COUNT]) -> i64 {
        let mut d = 0i64;
        for i in 0..PARAMETER_COUNT {
            let di = (target[i] - self.maxs[i])
                .max(self.mins[i] - target[i])
                .max(0);
            d += di * di;
        }
        d
    }

    #[inline]
    const fn is_leaf(&self) -> bool {
        self.children_count == 0
    }
}

/// Compact parameter bounds parallel to `values`, speeding up the
/// warm-start distance calculation without touching the larger `Parameter` array.
#[derive(Clone, Copy)]
struct CompactParameterSpace {
    mins: [i16; PARAMETER_COUNT],
    maxs: [i16; PARAMETER_COUNT],
}

impl CompactParameterSpace {
    #[inline]
    fn distance<const SKIP_OFFSET: bool>(&self, target: &[i64; PARAMETER_COUNT]) -> i64 {
        let mut d = 0i64;
        macro_rules! add_dimension {
            ($index:expr) => {{
                let max = i64::from(self.maxs[$index]);
                let min = i64::from(self.mins[$index]);
                let di = (target[$index] - max).max(min - target[$index]).max(0);
                d += di * di;
            }};
        }
        add_dimension!(4);
        add_dimension!(0);
        add_dimension!(3);
        add_dimension!(5);
        add_dimension!(1);
        add_dimension!(2);
        if !SKIP_OFFSET {
            add_dimension!(6);
        }
        d
    }
}

/// Flatten an R-Tree into a contiguous `Vec` using BFS ordering.
///
/// BFS guarantees that all children of the same parent occupy contiguous
/// indices, which is the key property for cache-efficient search.
fn flatten_tree(root: RTreeNode) -> Vec<WideFlatNode> {
    use std::collections::VecDeque;

    let mut nodes: Vec<WideFlatNode> = Vec::new();
    // Queue of (children_batch, parent_flat_index).
    // Each batch is a Vec of siblings that will be laid out contiguously.
    let mut queue: VecDeque<(Vec<RTreeNode>, Option<u32>)> = VecDeque::new();
    queue.push_back((vec![root], None));

    while let Some((batch, parent_idx)) = queue.pop_front() {
        let batch_start = nodes.len() as u32;

        // Fix up parent's children_start to point to this batch
        if let Some(pidx) = parent_idx {
            nodes[pidx as usize].children_start = batch_start;
        }

        for node in batch {
            let flat_idx = nodes.len() as u32;
            match node {
                RTreeNode::Leaf {
                    parameter_space,
                    value_index,
                } => {
                    nodes.push(WideFlatNode {
                        mins: parameter_space.map(|p| p.min),
                        maxs: parameter_space.map(|p| p.max),
                        value_index: value_index as u32,
                        children_start: 0,
                        children_count: 0,
                    });
                }
                RTreeNode::SubTree {
                    parameter_space,
                    children,
                } => {
                    let children_count = children.len() as u8;
                    nodes.push(WideFlatNode {
                        mins: parameter_space.map(|p| p.min),
                        maxs: parameter_space.map(|p| p.max),
                        value_index: u32::MAX,
                        children_start: 0, // fixed up when children batch is processed
                        children_count,
                    });
                    queue.push_back((children, Some(flat_idx)));
                }
            }
        }
    }

    nodes
}

fn compact_nodes(wide: &[WideFlatNode]) -> Option<Vec<FlatNode>> {
    if wide.len() >= COMPACT_MAX_NODES {
        return None;
    }
    let mut nodes = Vec::with_capacity(wide.len());
    for node in wide {
        let mut mins = [0i16; PARAMETER_COUNT];
        let mut maxs = [0i16; PARAMETER_COUNT];
        for i in 0..PARAMETER_COUNT {
            mins[i] = i16::try_from(node.mins[i]).ok()?;
            maxs[i] = i16::try_from(node.maxs[i]).ok()?;
        }
        let data = if node.is_leaf() {
            if node.value_index & LEAF_FLAG != 0 {
                return None;
            }
            LEAF_FLAG | node.value_index
        } else {
            let count = usize::from(node.children_count);
            if count > COMPACT_MAX_CHILDREN || node.children_start as usize >= COMPACT_MAX_NODES {
                return None;
            }
            node.children_start | ((count as u32) << 24)
        };
        nodes.push(FlatNode { mins, maxs, data });
    }
    Some(nodes)
}

/// Search the compact flat R-Tree for the nearest leaf to the target.
///
/// Matches vanilla's `SubTree.search()` which passes the candidate through
/// recursion and checks the returned leaf distance against the local best.
fn search_nearest<const SKIP_OFFSET: bool>(
    nodes: &[FlatNode],
    root: &FlatNode,
    target: &[i64; PARAMETER_COUNT],
    best_dist: &mut i64,
    best_idx: &mut Option<u32>,
) {
    if *best_dist == 0 {
        return;
    }

    // Iterative depth-first traversal preserving vanilla's recursive child order.
    // Fanout is at least 19 for every non-leaf split below the root, so the
    // depth is at most 6 for the maximum encodable compact node count.
    let mut stack: [&[FlatNode]; 8] = [&[]; 8];
    let mut depth = 0_usize;
    let start = root.children_start();
    let mut children = &nodes[start..start + root.children_count()];

    loop {
        while let Some((child, rest)) = children.split_first() {
            children = rest;
            let child_dist = child.distance_until::<SKIP_OFFSET>(target, *best_dist);
            // Vanilla uses strict > for pruning (skips equal distance)
            if *best_dist > child_dist {
                if child.is_leaf() {
                    // Leaf: child_dist IS the exact distance — no recursion needed
                    *best_dist = child_dist;
                    *best_idx = Some(child.value_index());
                    if child_dist == 0 {
                        return;
                    }
                } else {
                    stack[depth] = children;
                    depth += 1;
                    let start = child.children_start();
                    children = &nodes[start..start + child.children_count()];
                }
            }
        }
        if depth == 0 {
            return;
        }
        depth -= 1;
        children = stack[depth];
    }
}

fn search_nearest_wide(
    nodes: &[WideFlatNode],
    node: &WideFlatNode,
    target: &[i64; PARAMETER_COUNT],
    best_dist: &mut i64,
    best_idx: &mut Option<u32>,
) {
    if *best_dist == 0 {
        return;
    }
    let start = node.children_start as usize;
    let end = start + node.children_count as usize;
    let children = &nodes[start..end];

    for child in children {
        let child_dist = child.distance(target);
        if *best_dist > child_dist {
            if child.is_leaf() {
                *best_dist = child_dist;
                *best_idx = Some(child.value_index);
                if child_dist == 0 {
                    return;
                }
            } else {
                search_nearest_wide(nodes, child, target, best_dist, best_idx);
                if *best_dist == 0 {
                    return;
                }
            }
        }
    }
}

/// A list of biome parameter points with their associated values.
///
/// Uses an R-Tree for lookup matching vanilla's `Climate.ParameterList`.
pub struct ParameterList<T> {
    /// The biome entries (parameter point, value pairs)
    values: Vec<(ParameterPoint, T)>,
    /// Cached parameter spaces for each value (for distance computation in lastResult)
    param_spaces: Vec<[Parameter; PARAMETER_COUNT]>,
    /// Compact bounds parallel to `values` when all bounds fit `i16`.
    compact_spaces: Option<Vec<CompactParameterSpace>>,
    /// Compact flat R-Tree nodes in BFS order. Root is at index 0.
    nodes: Vec<FlatNode>,
    /// Whether every parameter space contains the target offset `0`, so the
    /// offset dimension can be omitted from compact distance evaluations.
    offset_distance_always_zero: bool,
    /// Fallback wide R-Tree for parameter spaces outside the compact range.
    wide_nodes: Option<Vec<WideFlatNode>>,
}

impl<T> ParameterList<T> {
    /// Create a new parameter list from values, building an R-Tree index.
    ///
    /// # Panics
    ///
    /// Panics if `values` is empty.
    #[must_use]
    pub fn new(values: Vec<(ParameterPoint, T)>) -> Self {
        assert!(!values.is_empty(), "Need at least one value");

        let param_spaces: Vec<[Parameter; PARAMETER_COUNT]> =
            values.iter().map(|(pp, _)| pp.parameter_space()).collect();

        // Build R-Tree from the parameter points
        let mut entries: Vec<BuildEntry> = values
            .iter()
            .enumerate()
            .map(|(i, (pp, _))| BuildEntry {
                parameter_space: pp.parameter_space(),
                index: i,
            })
            .collect();

        let root = build_tree(&mut entries);
        let wide = flatten_tree(root);
        let (nodes, wide_nodes) = match compact_nodes(&wide) {
            Some(nodes) => (nodes, None),
            None => (Vec::new(), Some(wide)),
        };
        let offset_distance_always_zero = param_spaces.iter().all(|space| {
            let offset = space[PARAMETER_COUNT - 1];
            offset.min <= 0 && offset.max >= 0
        });
        let compact_spaces = if wide_nodes.is_none() {
            param_spaces
                .iter()
                .map(|space| {
                    let mut mins = [0i16; PARAMETER_COUNT];
                    let mut maxs = [0i16; PARAMETER_COUNT];
                    for i in 0..PARAMETER_COUNT {
                        mins[i] = i16::try_from(space[i].min).ok()?;
                        maxs[i] = i16::try_from(space[i].max).ok()?;
                    }
                    Some(CompactParameterSpace { mins, maxs })
                })
                .collect::<Option<Vec<_>>>()
        } else {
            None
        };

        Self {
            values,
            param_spaces,
            compact_spaces,
            nodes,
            offset_distance_always_zero,
            wide_nodes,
        }
    }

    /// Get the underlying values.
    #[must_use]
    pub fn values(&self) -> &[(ParameterPoint, T)] {
        &self.values
    }

    /// Find the best matching value for a target point (no caching).
    ///
    /// Uses R-Tree search matching vanilla's `Climate.ParameterList.findValue()`.
    ///
    /// Note: Vanilla warm-starts with `lastResult` via `ThreadLocal`, which can
    /// affect tie-breaking on equal-distance candidates. This version starts
    /// from `i64::MAX` (no warm-start). Use `find_value_cached` for the hot
    /// path to match vanilla's tie-breaking behavior.
    ///
    /// # Panics
    ///
    /// Panics if the R-Tree search fails to find any matching value.
    #[must_use]
    pub fn find_value(&self, target: &TargetPoint) -> &T {
        let target_array = target.to_parameter_array();
        if let Some(nodes) = &self.wide_nodes {
            let root = &nodes[0];
            if root.is_leaf() {
                return &self.values[root.value_index as usize].1;
            }
            let mut best_dist = i64::MAX;
            let mut best_idx = None;
            search_nearest_wide(nodes, root, &target_array, &mut best_dist, &mut best_idx);
            return &self.values
                [best_idx.expect("R-Tree search should always find a value") as usize]
                .1;
        }
        let root = &self.nodes[0];
        if root.is_leaf() {
            return &self.values[root.value_index() as usize].1;
        }
        let mut best_dist = i64::MAX;
        let mut best_idx = None;
        if self.offset_distance_always_zero {
            search_nearest::<true>(
                &self.nodes,
                root,
                &target_array,
                &mut best_dist,
                &mut best_idx,
            );
        } else {
            search_nearest::<false>(
                &self.nodes,
                root,
                &target_array,
                &mut best_dist,
                &mut best_idx,
            );
        }
        &self.values[best_idx.expect("R-Tree search should always find a value") as usize].1
    }

    /// Find the best matching value with lastResult caching.
    ///
    /// Matches vanilla's `Climate.ParameterList.findValue()` with `ThreadLocal`
    /// `lastNode` warm-starting. The cache stores the index of the last result,
    /// which is used as the initial candidate for the next search, improving
    /// both performance and tie-breaking behavior.
    ///
    /// # Panics
    ///
    /// Panics if the R-Tree search fails to find any matching value.
    #[must_use]
    pub fn find_value_cached(&self, target: &TargetPoint, cache: &mut Option<usize>) -> &T {
        let target_array = target.to_parameter_array();

        if let Some(nodes) = &self.wide_nodes {
            let root = &nodes[0];
            if root.is_leaf() {
                let idx = root.value_index as usize;
                *cache = Some(idx);
                return &self.values[idx].1;
            }
            let (mut best_dist, init_idx) =
                self.cached_initial_distance::<false>(&target_array, *cache);
            let mut best_idx = init_idx;
            if best_dist != 0 {
                search_nearest_wide(nodes, root, &target_array, &mut best_dist, &mut best_idx);
            }
            let result_idx = best_idx.expect("R-Tree search should always find a value") as usize;
            *cache = Some(result_idx);
            return &self.values[result_idx].1;
        }

        let root = &self.nodes[0];
        if root.is_leaf() {
            let idx = root.value_index() as usize;
            *cache = Some(idx);
            return &self.values[idx].1;
        }

        let (mut best_dist, init_idx) = if self.offset_distance_always_zero {
            self.cached_initial_distance::<true>(&target_array, *cache)
        } else {
            self.cached_initial_distance::<false>(&target_array, *cache)
        };

        let mut best_idx = init_idx;
        if best_dist != 0 {
            if self.offset_distance_always_zero {
                search_nearest::<true>(
                    &self.nodes,
                    root,
                    &target_array,
                    &mut best_dist,
                    &mut best_idx,
                );
            } else {
                search_nearest::<false>(
                    &self.nodes,
                    root,
                    &target_array,
                    &mut best_dist,
                    &mut best_idx,
                );
            }
        }
        let result_idx = best_idx.expect("R-Tree search should always find a value") as usize;

        *cache = Some(result_idx);
        &self.values[result_idx].1
    }

    #[inline]
    fn cached_initial_distance<const SKIP_OFFSET: bool>(
        &self,
        target_array: &[i64; PARAMETER_COUNT],
        cache: Option<usize>,
    ) -> (i64, Option<u32>) {
        match cache {
            Some(idx) => {
                if let Some(compact) = &self.compact_spaces {
                    let d = compact[idx].distance::<SKIP_OFFSET>(target_array);
                    return (d, Some(idx as u32));
                }
                let ps = &self.param_spaces[idx];
                let mut d = 0i64;
                for i in 0..PARAMETER_COUNT {
                    let di = ps[i].distance(target_array[i]);
                    d += di * di;
                }
                (d, Some(idx as u32))
            }
            None => (i64::MAX, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parameter_list_find_value() {
        let values = vec![
            (
                ParameterPoint::new(
                    Parameter::new(-10000, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    0,
                ),
                "cold",
            ),
            (
                ParameterPoint::new(
                    Parameter::new(0, 10000),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    0,
                ),
                "hot",
            ),
        ];

        let list = ParameterList::new(values);

        // Cold biome should match negative temperature
        let cold_target = TargetPoint::new(-5000, 0, 0, 0, 0, 0);
        assert_eq!(*list.find_value(&cold_target), "cold");

        // Hot biome should match positive temperature
        let hot_target = TargetPoint::new(5000, 0, 0, 0, 0, 0);
        assert_eq!(*list.find_value(&hot_target), "hot");
    }

    fn reference_search(
        nodes: &[FlatNode],
        node: &FlatNode,
        target: &[i64; PARAMETER_COUNT],
        best_dist: &mut i64,
        best_idx: &mut Option<u32>,
    ) {
        let start = node.children_start();
        let end = start + node.children_count();
        for child in &nodes[start..end] {
            let mut child_dist = 0i64;
            for i in 0..PARAMETER_COUNT {
                let max = i64::from(child.maxs[i]);
                let min = i64::from(child.mins[i]);
                let di = (target[i] - max).max(min - target[i]).max(0);
                child_dist += di * di;
            }
            if *best_dist > child_dist {
                if child.is_leaf() {
                    *best_dist = child_dist;
                    *best_idx = Some(child.value_index());
                } else {
                    reference_search(nodes, child, target, best_dist, best_idx);
                }
            }
        }
    }

    #[test]
    fn test_compact_search_matches_reference_with_cache() {
        let mut entries = Vec::new();
        let mut state = 0x1234_5678_9abc_def0_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for index in 0..300 {
            let mut bounds = |scale: i64| {
                let center = (next() % (scale as u64 * 2 + 1)) as i64 - scale;
                let width = (next() % 3000) as i64;
                Parameter::new(center - width, center + width)
            };
            entries.push((
                ParameterPoint::new(
                    bounds(10000),
                    bounds(10000),
                    bounds(12000),
                    bounds(10000),
                    bounds(15000),
                    bounds(10000),
                    0,
                ),
                index,
            ));
        }
        let list = ParameterList::new(entries);
        let root = &list.nodes[0];
        let mut cache = None;
        for step in 0..20000 {
            let t = TargetPoint::new(
                (next() % 30001) as i64 - 15000,
                (next() % 30001) as i64 - 15000,
                (next() % 35001) as i64 - 17000,
                (next() % 30001) as i64 - 15000,
                (next() % 45001) as i64 - 20000,
                (next() % 30001) as i64 - 15000,
            );
            let arr = t.to_parameter_array();
            let (mut best_dist, init_idx) = list.cached_initial_distance::<true>(&arr, cache);
            let mut best_idx = init_idx;
            reference_search(&list.nodes, root, &arr, &mut best_dist, &mut best_idx);
            let expected = best_idx.expect("reference search should find a value");
            let actual = *list.find_value_cached(&t, &mut cache);
            assert_eq!(actual, expected as usize, "step {step}");
        }
    }

    #[test]
    fn test_parameter_list_wide_fallback_and_cached_lookup() {
        let values = vec![
            (
                ParameterPoint::new(
                    Parameter::new(-100_000, -50_000),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    0,
                ),
                "left",
            ),
            (
                ParameterPoint::new(
                    Parameter::new(50_000, 100_000),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    Parameter::new(0, 0),
                    0,
                ),
                "right",
            ),
        ];

        let list = ParameterList::new(values);
        assert!(list.wide_nodes.is_some());

        let left_target = TargetPoint::new(-75_000, 0, 0, 0, 0, 0);
        let right_target = TargetPoint::new(75_000, 0, 0, 0, 0, 0);
        assert_eq!(*list.find_value(&left_target), "left");
        assert_eq!(*list.find_value(&right_target), "right");

        let mut cache = None;
        assert_eq!(*list.find_value_cached(&right_target, &mut cache), "right");
        assert_eq!(*list.find_value_cached(&right_target, &mut cache), "right");
        assert_eq!(*list.find_value_cached(&left_target, &mut cache), "left");
    }
}
