//! Clustering of unknown faces (DESIGN.md §8 "Unknown faces").
//!
//! Faces are points on the unit sphere; the graph links each face to its `k` most
//! similar faces with cosine similarity ≥ `threshold`.
//!
//! * **Incremental** ([`assign`] when few points are new): existing labels are pinned.
//!   Each new face, in id order, joins the label with the largest summed similarity
//!   among its already-placed neighbours. When it links (≥ 2 edges each) to several
//!   clusters, those clusters merge into the largest one (that label survives). A new
//!   face without labelled neighbours forms a new cluster with its unlabelled
//!   neighbours once they number at least `min_size`.
//! * **Full** (when most points are new, e.g. the first pass or after a model change):
//!   Chinese whispers (Biemann 2006) over the symmetric kNN graph, nodes visited in id
//!   order with ties to the smaller label, so the result is deterministic; then each
//!   resulting cluster reuses the old label it overlaps most (largest clusters first),
//!   so labels survive re-clustering where possible.
//!
//! In both modes clusters smaller than `min_size` are dissolved (no label), and new
//! labels come from a monotonic counter (never reused, always ≥ 1).

use std::collections::{BTreeMap, BTreeSet};

use crate::vectors::{Matrix, top_k, top_k_where};

/// Clustering parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Minimum cosine similarity of a graph edge.
    pub threshold: f32,
    /// Neighbours per point.
    pub k: usize,
    /// Smallest cluster kept.
    pub min_size: usize,
}

/// Fraction of new points above which a full re-clustering is run.
pub const FULL_FRACTION: f64 = 0.5;

/// Assigns cluster labels. `labels[i]` is point `i`'s current label, `is_new[i]` says
/// whether it is new to clustering; `next_label` is the label counter (updated).
/// Returns the new labels (same order).
pub fn assign(
    vecs: &Matrix,
    labels: &[Option<i64>],
    is_new: &[bool],
    p: &Params,
    next_label: &mut i64,
) -> Vec<Option<i64>> {
    let n = vecs.len().min(labels.len()).min(is_new.len());
    *next_label = (*next_label).max(1);
    let new_count = is_new[..n].iter().filter(|b| **b).count();
    if n > 0 && new_count as f64 > FULL_FRACTION * n as f64 {
        full(vecs, &labels[..n], p, next_label)
    } else {
        incremental(vecs, &labels[..n], &is_new[..n], p, next_label)
    }
}

fn fresh(next_label: &mut i64) -> i64 {
    let l = *next_label;
    *next_label = next_label.saturating_add(1);
    l
}

fn dissolve_small(labels: &mut [Option<i64>], min_size: usize) {
    let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
    for l in labels.iter().flatten() {
        *sizes.entry(*l).or_default() += 1;
    }
    for l in labels.iter_mut() {
        if l.is_some_and(|v| sizes.get(&v).copied().unwrap_or(0) < min_size) {
            *l = None;
        }
    }
}

/// Incremental mode (see the module docs).
pub fn incremental(
    vecs: &Matrix,
    old: &[Option<i64>],
    is_new: &[bool],
    p: &Params,
    next_label: &mut i64,
) -> Vec<Option<i64>> {
    let n = old.len();
    let mut labels: Vec<Option<i64>> = (0..n)
        .map(|i| if is_new[i] { None } else { old[i] })
        .collect();
    let mut placed: Vec<bool> = is_new.iter().map(|b| !b).collect();
    let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
    for l in labels.iter().flatten() {
        *sizes.entry(*l).or_default() += 1;
    }
    for i in (0..n).filter(|&i| is_new[i]) {
        // Only placed points are candidates: a pre-filtered candidate list could be
        // filled by not-yet-placed new faces and hide every placed neighbour.
        let nbrs = top_k_where(vecs, vecs.row(i), p.k, p.threshold, |j| j != i && placed[j]);
        let mut weight: BTreeMap<i64, (f32, usize)> = BTreeMap::new();
        for nb in &nbrs {
            if let Some(l) = labels[nb.index] {
                let e = weight.entry(l).or_default();
                e.0 += nb.sim;
                e.1 += 1;
            }
        }
        let bridged: Vec<i64> = weight
            .iter()
            .filter(|(_, (_, c))| *c >= 2)
            .map(|(l, _)| *l)
            .collect();
        if bridged.len() >= 2 {
            // The face links (≥ 2 edges each) to several clusters: they merge into the
            // largest, whatever cluster the face itself ends up in.
            let target = bridged
                .iter()
                .copied()
                .max_by_key(|l| (sizes.get(l).copied().unwrap_or(0), std::cmp::Reverse(*l)))
                .unwrap_or(bridged[0]);
            for l in labels.iter_mut() {
                if let Some(v) = *l
                    && v != target
                    && bridged.contains(&v)
                {
                    *l = Some(target);
                }
            }
            let mut merged = (0.0f32, 0usize);
            for l in &bridged {
                if let Some(w) = weight.remove(l) {
                    merged.0 += w.0;
                    merged.1 += w.1;
                }
                if *l != target {
                    let size = sizes.remove(l).unwrap_or(0);
                    *sizes.entry(target).or_default() += size;
                }
            }
            weight.insert(target, merged);
        }
        if let Some((&best, _)) = weight
            .iter()
            .max_by(|a, b| a.1.0.total_cmp(&b.1.0).then(b.0.cmp(a.0)))
        {
            labels[i] = Some(best);
            *sizes.entry(best).or_default() += 1;
        } else {
            let noise: Vec<usize> = nbrs
                .iter()
                .filter(|nb| labels[nb.index].is_none())
                .map(|nb| nb.index)
                .collect();
            if noise.len() + 1 >= p.min_size.max(1) {
                let l = fresh(next_label);
                labels[i] = Some(l);
                for j in &noise {
                    labels[*j] = Some(l);
                }
                sizes.insert(l, noise.len() + 1);
            }
        }
        placed[i] = true;
    }
    dissolve_small(&mut labels, p.min_size);
    labels
}

/// Full mode: Chinese whispers plus label reuse (see the module docs).
pub fn full(
    vecs: &Matrix,
    old: &[Option<i64>],
    p: &Params,
    next_label: &mut i64,
) -> Vec<Option<i64>> {
    let n = old.len();
    let mut adj: Vec<BTreeMap<usize, f32>> = vec![BTreeMap::new(); n];
    for i in 0..n {
        for nb in top_k(vecs, vecs.row(i), p.k, p.threshold, Some(i)) {
            let w = nb.sim;
            let e = adj[i].entry(nb.index).or_insert(w);
            *e = e.max(w);
            let e = adj[nb.index].entry(i).or_insert(w);
            *e = e.max(w);
        }
    }
    let mut cw: Vec<usize> = (0..n).collect();
    for _ in 0..30 {
        let mut changed = false;
        for i in 0..n {
            if adj[i].is_empty() {
                continue;
            }
            let mut score: BTreeMap<usize, f32> = BTreeMap::new();
            for (&j, &w) in &adj[i] {
                *score.entry(cw[j]).or_default() += w;
            }
            if let Some((&best, _)) = score
                .iter()
                .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
                && best != cw[i]
            {
                cw[i] = best;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, g) in cw.iter().enumerate() {
        groups.entry(*g).or_default().push(i);
    }
    let mut groups: Vec<Vec<usize>> = groups
        .into_values()
        .filter(|g| g.len() >= p.min_size.max(1))
        .collect();
    // Largest first, then by smallest member (deterministic).
    groups.sort_by(|a, b| b.len().cmp(&a.len()).then(a[0].cmp(&b[0])));
    let mut labels = vec![None; n];
    let mut taken: BTreeSet<i64> = BTreeSet::new();
    for g in groups {
        let mut overlap: BTreeMap<i64, usize> = BTreeMap::new();
        for &i in &g {
            if let Some(l) = old[i] {
                *overlap.entry(l).or_default() += 1;
            }
        }
        let reuse = overlap
            .iter()
            .filter(|(l, _)| !taken.contains(l))
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(l, _)| *l);
        let l = reuse.unwrap_or_else(|| fresh(next_label));
        taken.insert(l);
        for i in g {
            labels[i] = Some(l);
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Points around `centres` (unit vectors in 8-D) with small deterministic noise.
    fn blobs(centres: &[usize], per: usize, noise: f32) -> Matrix {
        let mut m = Matrix::new(8);
        for (ci, &c) in centres.iter().enumerate() {
            for j in 0..per {
                let mut v = [0.0f32; 8];
                v[c % 8] = 1.0;
                v[(c + 1 + j) % 8] += noise * (((ci * 31 + j * 17) % 7) as f32 / 7.0 - 0.5);
                v[(c + 3) % 8] += noise * (((ci * 13 + j * 5) % 5) as f32 / 5.0 - 0.5);
                crate::vectors::normalize(&mut v);
                m.push(&v);
            }
        }
        m
    }

    const P: Params = Params {
        threshold: 0.8,
        k: 10,
        min_size: 3,
    };

    #[test]
    fn separates_blobs_in_both_modes() {
        let m = blobs(&[0, 4], 6, 0.2);
        let mut next = 1;
        let full_l = full(&m, &[None; 12], &P, &mut next);
        assert!(full_l.iter().all(|l| l.is_some()));
        assert_eq!(full_l[..6].iter().collect::<BTreeSet<_>>().len(), 1);
        assert_ne!(full_l[0], full_l[6]);
        let mut next2 = 1;
        let inc = incremental(&m, &[None; 12], &[true; 12], &P, &mut next2);
        assert!(inc.iter().all(|l| l.is_some()), "{inc:?}");
        assert_ne!(inc[0], inc[6]);
    }

    #[test]
    fn small_groups_are_dissolved() {
        let m = blobs(&[0, 4], 2, 0.1);
        let mut next = 1;
        assert!(
            full(&m, &[None; 4], &P, &mut next)
                .iter()
                .all(|l| l.is_none())
        );
        let mut next = 1;
        assert!(
            incremental(&m, &[None; 4], &[true; 4], &P, &mut next)
                .iter()
                .all(|l| l.is_none())
        );
    }

    #[test]
    fn dense_new_batch_still_finds_the_existing_cluster() {
        // An existing cluster (label 7) and a batch of near-identical new faces that are
        // closer to each other than to it, but still above the threshold. The batch
        // outnumbers any fixed candidate pre-filter; it must join label 7.
        let p = Params {
            threshold: 0.8,
            k: 2,
            min_size: 3,
        };
        let mut m = Matrix::new(8);
        let mut old = Vec::new();
        let mut is_new = Vec::new();
        for j in 0..5 {
            let mut v = [0.0f32; 8];
            v[0] = 1.0;
            v[1] = 0.45;
            v[2] = 0.01 * j as f32;
            crate::vectors::normalize(&mut v);
            m.push(&v);
            old.push(Some(7));
            is_new.push(false);
        }
        for _ in 0..40 {
            let mut v = [0.0f32; 8];
            v[0] = 1.0;
            m.push(&v);
            old.push(None);
            is_new.push(true);
        }
        let mut next = 8;
        let l = incremental(&m, &old, &is_new, &p, &mut next);
        assert!(l.iter().all(|x| *x == Some(7)), "{l:?}");
        assert_eq!(next, 8, "no new label");
    }

    #[test]
    fn bridge_merges_even_when_another_cluster_has_the_strongest_edge() {
        // The new face has one very strong edge into cluster 1 and two weak edges each
        // into clusters 2 and 3: it bridges 2 and 3, which must merge.
        let p = Params {
            threshold: 0.42,
            k: 5,
            min_size: 3,
        };
        let unit = |pairs: &[(usize, f32)]| {
            let mut v = [0.0f32; 8];
            for &(i, x) in pairs {
                v[i] = x;
            }
            crate::vectors::normalize(&mut v);
            v
        };
        let weak = (1.0f32 - 0.45 * 0.45).sqrt();
        type Row = ([(usize, f32); 2], Option<i64>);
        let rows: [Row; 10] = [
            ([(0, 0.99), (1, (1.0f32 - 0.99 * 0.99).sqrt())], Some(1)),
            ([(6, 1.0), (7, 0.1)], Some(1)),
            ([(6, 1.0), (7, 0.2)], Some(1)),
            ([(0, 0.45), (2, weak)], Some(2)),
            ([(0, 0.45), (3, weak)], Some(2)),
            ([(7, 1.0), (6, 0.1)], Some(2)),
            ([(0, 0.45), (4, weak)], Some(3)),
            ([(0, 0.45), (5, weak)], Some(3)),
            ([(7, 1.0), (6, 0.2)], Some(3)),
            ([(0, 1.0), (0, 1.0)], None),
        ];
        let mut m = Matrix::new(8);
        for (v, _) in &rows {
            m.push(&unit(v));
        }
        let old: Vec<Option<i64>> = rows.iter().map(|(_, l)| *l).collect();
        let is_new: Vec<bool> = old.iter().map(Option::is_none).collect();
        let mut next = 4;
        let l = incremental(&m, &old, &is_new, &p, &mut next);
        assert_eq!(&l[..3], &[Some(1); 3], "cluster 1 untouched: {l:?}");
        assert_eq!(
            &l[3..],
            &[Some(2); 7],
            "2 and 3 merged, face joins them: {l:?}"
        );
        assert_eq!(next, 4);
    }

    #[test]
    fn full_reuses_old_labels() {
        let m = blobs(&[0, 4], 5, 0.2);
        let old: Vec<Option<i64>> = (0..10).map(|i| Some(if i < 5 { 7 } else { 3 })).collect();
        let mut next = 10;
        let l = full(&m, &old, &P, &mut next);
        assert_eq!(l, old);
        assert_eq!(next, 10, "no fresh labels needed");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Invariants: labels ≥ 1; every kept cluster has ≥ min_size members;
        /// deterministic; re-running with nothing new changes nothing; points far from
        /// everything (a new orthogonal blob) do not move existing labels.
        #[test]
        fn clustering_invariants(
            centres in proptest::collection::vec(0usize..8, 1..4),
            per in 1usize..7,
            noise in 0.0f32..0.6,
            min_size in 1usize..5,
            new_mask in proptest::collection::vec(any::<bool>(), 28),
        ) {
            let p = Params { threshold: 0.75, k: 8, min_size };
            let m = blobs(&centres, per, noise);
            let n = m.len();
            let is_new: Vec<bool> = (0..n).map(|i| new_mask[i % new_mask.len()]).collect();
            let start: Vec<Option<i64>> = vec![None; n];
            let mut next = 1;
            let a = assign(&m, &start, &is_new, &p, &mut next);
            let mut next_b = 1;
            let b = assign(&m, &start, &is_new, &p, &mut next_b);
            prop_assert_eq!(&a, &b);
            prop_assert_eq!(next, next_b);
            let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
            for l in a.iter().flatten() {
                prop_assert!(*l >= 1);
                prop_assert!(*l < next);
                *sizes.entry(*l).or_default() += 1;
            }
            for s in sizes.values() {
                prop_assert!(*s >= min_size);
            }
            // Idempotent: nothing new → labels unchanged.
            let mut next_c = next;
            let c = assign(&m, &a, &vec![false; n], &p, &mut next_c);
            prop_assert_eq!(&c, &a);
            prop_assert_eq!(next_c, next);
            // Stability: append an orthogonal-ish far blob as new points.
            let mut grown = m.clone();
            let mut far = [0.0f32; 8];
            far[0] = 1.0;
            far[1] = -1.0;
            far[2] = 1.0;
            far[3] = -1.0;
            far[4] = 1.0;
            far[5] = -1.0;
            far[6] = 1.0;
            far[7] = -1.0;
            crate::vectors::normalize(&mut far);
            let similar_to_far = (0..n).any(|i| crate::vectors::dot(m.row(i), &far) >= p.threshold);
            for _ in 0..2 {
                grown.push(&far);
            }
            let mut labels = a.clone();
            labels.extend([None, None]);
            let mut mask = vec![false; n];
            mask.extend([true, true]);
            let mut next_d = next;
            let d = assign(&grown, &labels, &mask, &p, &mut next_d);
            // (n ≥ 2: the two new points are a minority, so the incremental mode runs.)
            if !similar_to_far && n >= 2 {
                prop_assert_eq!(&d[..n], &a[..]);
            }
        }
    }
}
