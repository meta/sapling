/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::hash::Hash;

pub trait GenericMap<K, V> {
    fn get<Q>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash;
    fn keys(&self) -> Box<dyn Iterator<Item = &K> + '_>;
}

impl<K, V> GenericMap<K, V> for &HashMap<K, V>
where
    K: Hash + Eq,
{
    fn get<Q>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash,
    {
        <HashMap<K, V>>::get(self, k)
    }

    fn keys(&self) -> Box<dyn Iterator<Item = &K> + '_> {
        Box::new(<HashMap<K, V>>::keys(self))
    }
}

impl<K, V> GenericMap<K, V> for &BTreeMap<K, V>
where
    K: Ord,
{
    fn get<Q>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash,
    {
        <BTreeMap<K, V>>::get(self, k)
    }

    fn keys(&self) -> Box<dyn Iterator<Item = &K> + '_> {
        Box::new(<BTreeMap<K, V>>::keys(self))
    }
}

/// Sort nodes of DAG topologically. Implemented as depth-first search with tail-call
/// eliminated. Complexity: `O(N)` map lookups where N is number of nodes.
/// It returns None if graph has a cycle.
/// Nodes with no outgoing edges will be *first* in the resulting vector i.e. ancestors go first
///
/// The function accepts either BTreeMap or HashMap. BTreeMap has advantage of providing
/// stable output.
pub fn sort_topological<T, M, V>(dag: M) -> Option<Vec<T>>
where
    T: Clone + Eq + Hash + Ord + 'static + Debug,
    M: GenericMap<T, V>, // either &BTreeMap or &HashMap
    for<'a> &'a V: IntoIterator<Item = &'a T>,
{
    sort_topological_starting_with_heads(dag, &[])
}

/// This method works like  sort topological but also takes a hint about which
/// heads should be traversed first with DFS.
///
/// There are many valid topological orders for non-linear DAGs. When there
/// are merges the starting point for the traversal matters a lot. If we
/// start from one of the heads the merge branches would be continuous parts
/// of the sorted list.  If we start from the leaves we might end up
/// interleaving merges which matters for some consumer of this sorted order.
pub fn sort_topological_starting_with_heads<T, M, V>(dag: M, heads: &[T]) -> Option<Vec<T>>
where
    T: Clone + Eq + Hash + Ord + 'static + Debug,
    M: GenericMap<T, V>, // either &BTreeMap or &HashMap
    for<'a> &'a V: IntoIterator<Item = &'a T>,
{
    /// Current state of the node in the DAG
    #[derive(Debug)]
    enum Mark {
        /// DFS is currently visiting the sub-DAG, reachable from this node
        /// *and* it entered this sub-DAG from this node. (the node is present
        /// deeper in the stack with `Action::Mark`). If there is an
        /// `InProgress` node at the end of the edge we are traversing,
        /// this means that the graph has a cycle.
        InProgress,
        /// The node has been visited before, and we have already visited
        /// the entire sub-DAG, reachable from this node
        Visited,
    }

    /// Action to be applied to the node, once we pop it from the stack
    #[derive(Debug)]
    enum Action<T> {
        /// Visit the node and every node, reachable from it, which has
        /// not been visited yet. Mark the node as `Mark::InProgress`
        Visit(T),
        /// Mark the node `Mark::Visited`, as we have just finished
        /// processing the entire sub-DAG reachable from it. This node
        /// no longer needs visiting
        Mark(T),
    }

    let mut marks = HashMap::new();
    let mut stack = Vec::new();
    let mut output = Vec::new();
    for node in heads.iter().chain(dag.keys()) {
        stack.push(Action::Visit(node));
        while let Some(action) = stack.pop() {
            match action {
                Action::Visit(node) => {
                    if let Some(mark) = marks.get(node) {
                        match mark {
                            Mark::InProgress => return None, // cycle
                            Mark::Visited => continue,
                        }
                    }
                    marks.insert(node, Mark::InProgress);
                    stack.push(Action::Mark(node));
                    if let Some(children) = dag.get(node) {
                        for child in children {
                            stack.push(Action::Visit(child));
                        }
                    }
                }
                Action::Mark(node) => {
                    marks.insert(node, Mark::Visited);
                    output.push(node.clone());
                }
            }
        }
    }

    Some(output)
}

/// Kosaraju's algorithm: each node's component id, for the graph whose nodes
/// are `0..edges.len()` and where `edges[node]` lists the nodes it has an edge
/// to. Two nodes share an id exactly when they are in the same strongly
/// connected component, and a component with an edge to another has the
/// smaller id. Iterative, so a long path cannot overflow the stack.
pub fn strongly_connected_components(edges: &[Vec<usize>]) -> Vec<usize> {
    let mut finished = Vec::with_capacity(edges.len());
    let mut seen = vec![false; edges.len()];
    for start in 0..edges.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut path = vec![(start, 0)];
        while let Some((node, next)) = path.pop() {
            match edges[node].get(next) {
                Some(&target) => {
                    path.push((node, next + 1));
                    if !std::mem::replace(&mut seen[target], true) {
                        path.push((target, 0));
                    }
                }
                None => finished.push(node),
            }
        }
    }

    let mut reverse = vec![Vec::new(); edges.len()];
    for (node, targets) in edges.iter().enumerate() {
        for &target in targets {
            reverse[target].push(node);
        }
    }
    let mut component = vec![usize::MAX; edges.len()];
    for (id, &start) in finished.iter().rev().enumerate() {
        if component[start] != usize::MAX {
            continue;
        }
        component[start] = id;
        let mut pending = vec![start];
        while let Some(node) = pending.pop() {
            for &source in &reverse[node] {
                if component[source] == usize::MAX {
                    component[source] = id;
                    pending.push(source);
                }
            }
        }
    }
    component
}

// Wrapper that allows traversing commits in toposorted order. The biggest difference
// from sort_topological function above is that it allows visiting multiple commits
// in parallel, however it requires the caller to mark which commits were already visited.
// E.g. for a graph like
// A
// |\
// B C
//
// `sort_topological` returns a single order [B, C, A]. It's not clear that B and C are independent
// of each other and can be processed in parallel.
//
// On the other hand TopoSortedDagTraversal::drain() method first returns [B, C],
// and once B and C are marked as visited then commit A is returned. This allows processing
// commits B and C in parallel.
pub struct TopoSortedDagTraversal<T> {
    child_to_parents: HashMap<T, BTreeSet<T>>,
    parent_to_children: HashMap<T, BTreeSet<T>>,
    q: VecDeque<T>,
}

impl<T> TopoSortedDagTraversal<T>
where
    T: Copy + Clone + Eq + Hash + Ord,
{
    pub fn new(child_to_parents: HashMap<T, Vec<T>>) -> Self {
        let child_to_parents = child_to_parents
            .into_iter()
            .map(|(v, parents)| {
                let parents = parents.into_iter().collect::<BTreeSet<_>>();
                (v, parents)
            })
            .collect::<HashMap<_, _>>();

        // Find revert mapping - from parent to child
        let mut parent_to_children: HashMap<_, BTreeSet<_>> = HashMap::new();
        for (child, parents) in &child_to_parents {
            for p in parents {
                parent_to_children.entry(*p).or_default().insert(*child);
            }
        }

        // If we have no parents, then we can just add it to the queue
        let mut q = VecDeque::new();
        for (child, parents) in &child_to_parents {
            if parents.is_empty() {
                q.push_back(*child);
            }
            // An entry from `parents` does not have to be a key in child_to_parents.
            // e.g. child_to_parents - {1 => {2}}. `2` is not a key in child_to_parents,
            // but we still want to return it, and that's why below we are
            // adding it to the queue.
            for p in parents.iter() {
                if !child_to_parents.contains_key(p) {
                    q.push_back(*p);
                }
            }
        }

        Self {
            child_to_parents,
            parent_to_children,
            q,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn drain(&mut self, max_to_drain: usize) -> impl Iterator<Item = T> + '_ {
        self.q.drain(..std::cmp::min(self.q.len(), max_to_drain))
    }

    pub fn visited(&mut self, visited: T) {
        let children = match self.parent_to_children.get_mut(&visited) {
            Some(children) => children,
            None => {
                return;
            }
        };

        for child in children.iter() {
            if let Some(parents) = self.child_to_parents.get_mut(child) {
                parents.remove(&visited);
                if parents.is_empty() {
                    self.q.push_back(*child);
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::collections::HashSet;

    use maplit::btreemap;
    use maplit::hashmap;
    use maplit::hashset;
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn sort_topological_test() {
        let res = sort_topological(&hashmap! {1 => vec![2]});
        assert_eq!(Some(vec![2, 1]), res);

        let res = sort_topological(&hashmap! {1 => vec![1]});
        assert_eq!(None, res);

        let res = sort_topological(&hashmap! {1 => vec![2], 2 => vec![3]});
        assert_eq!(Some(vec![3, 2, 1]), res);

        let res = sort_topological(&hashmap! {1 => vec![2, 3], 2 => vec![3]});
        assert_eq!(Some(vec![3, 2, 1]), res);

        let res = sort_topological(&hashmap! {1 => vec![2, 3], 2 => vec![4], 3 => vec![4]});
        assert!(Some(vec![4, 3, 2, 1]) == res || Some(vec![4, 2, 3, 1]) == res);

        let res = sort_topological_starting_with_heads(
            &hashmap! {1 => vec![2, 4], 2 => vec![3], 4 => vec![5]},
            &[1],
        );
        assert!(Some(vec![5, 4, 3, 2, 1]) == res || Some(vec![3, 2, 5, 4, 1]) == res);

        let res = sort_topological_starting_with_heads(
            &hashmap! {1 => vec![2, 4], 2 => vec![3], 4 => vec![5]},
            &[4],
        );
        assert!(Some(vec![5, 4, 3, 2, 1]) == res);

        let res = sort_topological_starting_with_heads(
            &btreemap! {1 => vec![2, 4], 2 => vec![3], 4 => vec![5]},
            &[2],
        );
        assert!(Some(vec![3, 2, 5, 4, 1]) == res);

        let res = sort_topological_starting_with_heads(
            &hashmap! {1 => vec![2, 4], 2 => vec![3], 4 => vec![5]},
            &[5, 3, 4],
        );
        assert!(Some(vec![5, 3, 4, 2, 1]) == res);
    }

    #[mononoke::test]
    fn strongly_connected_components_test() {
        assert_eq!(strongly_connected_components(&[]), Vec::<usize>::new());

        // Without cycles, each node is its own component, and a node comes
        // after the nodes with an edge to it: 2 -> 0 -> 1.
        assert_eq!(
            strongly_connected_components(&[vec![1], vec![], vec![0]]),
            vec![1, 2, 0]
        );

        // A self-loop is a component of one.
        assert_eq!(strongly_connected_components(&[vec![0]]), vec![0]);

        // Two cycles, {0, 1} and {2, 3, 4}, joined by 1 -> 2; 5 is alone.
        let component = strongly_connected_components(&[
            vec![1],
            vec![0, 2],
            vec![3],
            vec![4],
            vec![2],
            vec![],
        ]);
        assert_eq!(component[0], component[1]);
        assert_eq!(component[2], component[3]);
        assert_eq!(component[2], component[4]);
        assert!(
            component[0] < component[2],
            "the cycle with the edge out comes first"
        );
        assert_eq!(
            component.iter().collect::<HashSet<_>>().len(),
            3,
            "5 is in a component of its own"
        );
    }

    #[mononoke::test]
    fn strongly_connected_components_long_chain() {
        // Deep enough to overflow the stack if the search recursed.
        let len = 1_000_000;
        let mut edges: Vec<Vec<usize>> = (0..len).map(|node| vec![node + 1]).collect();
        edges[len - 1] = vec![0];
        let component = strongly_connected_components(&edges);
        assert!(
            component.iter().all(|&id| id == component[0]),
            "a ring is one component"
        );

        edges[len - 1] = Vec::new();
        assert_eq!(
            strongly_connected_components(&edges),
            (0..len).collect::<Vec<_>>(),
            "a chain is one component per node, in chain order"
        );
    }

    #[mononoke::test]
    fn topo_sorted_traversal() {
        let mut dag = TopoSortedDagTraversal::new(hashmap! {1 => vec![]});
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![1]);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), Vec::<i32>::new());

        let mut dag = TopoSortedDagTraversal::new(hashmap! {1 => vec![2], 2 => vec![3]});
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![3]);
        dag.visited(3);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![2]);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), Vec::<i32>::new());
        dag.visited(2);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![1]);

        //   1
        //  / \
        // 2   3
        //  \ /
        //   4
        let mut dag = TopoSortedDagTraversal::new(
            hashmap! {1 => vec![2, 3], 2 => vec![4], 3 => vec![4], 4 => vec![]},
        );
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![4]);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), Vec::<i32>::new());
        dag.visited(4);
        assert_eq!(dag.drain(10).collect::<HashSet<_>>(), hashset![2, 3]);
        dag.visited(2);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), Vec::<i32>::new());
        dag.visited(3);
        assert_eq!(dag.drain(10).collect::<Vec<_>>(), vec![1]);

        //   1
        //  / \
        // 2   3
        // |   |
        // 4   5
        let mut dag = TopoSortedDagTraversal::new(
            hashmap! {1 => vec![2, 3], 2 => vec![4], 3 => vec![5], 4 => vec![], 5 => vec![]},
        );
        assert_eq!(dag.drain(2).collect::<HashSet<_>>(), hashset![4, 5]);
        dag.visited(4);
        dag.visited(5);
        assert_eq!(dag.drain(2).collect::<HashSet<_>>(), hashset![2, 3]);
        dag.visited(2);
        dag.visited(3);
        assert_eq!(dag.drain(2).collect::<HashSet<_>>(), hashset![1]);
    }
}
