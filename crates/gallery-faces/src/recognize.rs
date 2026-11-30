//! Recognition (DESIGN.md §8): exact cosine nearest neighbour of a face among the
//! seeds — faces confirmed by a user or an importer (never auto-confirmed ones) and
//! person-level reference embeddings ([`crate::references`]) — skipping people the
//! face was rejected for.
//!
//! The two kinds of seed carry different weight: a reference (a contact photo) can
//! produce a suggestion but never an automatic confirmation on its own
//! ([`decide_evidence`]).

use std::collections::BTreeSet;

use gallery_types::PersonId;

use crate::settings::Thresholds;
use crate::vectors::{Matrix, dot};

/// Seeds: one row per seed face or reference embedding, with its person.
#[derive(Debug, Clone, Default)]
pub struct Seeds {
    /// Embeddings.
    pub vecs: Matrix,
    /// Person of each row.
    pub people: Vec<PersonId>,
    /// Whether each row is a person-level reference (else a confirmed face).
    pub reference: Vec<bool>,
}

impl Seeds {
    /// Empty seeds of dimension `dim`.
    pub fn new(dim: usize) -> Self {
        Self {
            vecs: Matrix::new(dim),
            people: Vec::new(),
            reference: Vec::new(),
        }
    }

    /// Adds a seed face (ignored when the dimension differs).
    pub fn push(&mut self, person: PersonId, v: &[f32]) {
        self.push_kind(person, v, false);
    }

    /// Adds a person-level reference embedding (ignored when the dimension differs).
    pub fn push_reference(&mut self, person: PersonId, v: &[f32]) {
        self.push_kind(person, v, true);
    }

    fn push_kind(&mut self, person: PersonId, v: &[f32], reference: bool) {
        if self.vecs.push(v) {
            self.people.push(person);
            self.reference.push(reference);
        }
    }

    /// Number of seeds.
    pub fn len(&self) -> usize {
        self.people.len()
    }

    /// Whether there are no seeds.
    pub fn is_empty(&self) -> bool {
        self.people.is_empty()
    }

    /// The seeds of `people` only.
    pub fn subset(&self, people: &BTreeSet<PersonId>) -> Seeds {
        let mut s = Seeds::new(self.vecs.dim());
        for (i, p) in self.people.iter().enumerate() {
            if people.contains(p) {
                s.push_kind(*p, self.vecs.row(i), self.is_reference(i));
            }
        }
        s
    }

    fn is_reference(&self, i: usize) -> bool {
        self.reference.get(i).copied().unwrap_or(false)
    }
}

/// The best match among seed faces and, separately, among references.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Evidence {
    /// Most similar seed face: person and similarity.
    pub face: Option<(PersonId, f32)>,
    /// Most similar reference embedding: person and similarity.
    pub reference: Option<(PersonId, f32)>,
}

fn better(candidate: (PersonId, f32), best: Option<(PersonId, f32)>) -> bool {
    match best {
        None => true,
        Some((bp, bs)) => candidate.1 > bs || (candidate.1 == bs && candidate.0 < bp),
    }
}

impl Evidence {
    /// The stronger of two pieces of evidence, per kind.
    pub fn max(self, other: Evidence) -> Evidence {
        Evidence {
            face: stronger(self.face, other.face),
            reference: stronger(self.reference, other.reference),
        }
    }

    /// The overall best match (a face wins a tie with a reference).
    pub fn best(&self) -> Option<(PersonId, f32)> {
        match (self.face, self.reference) {
            (Some(f), Some(r)) => Some(if r.1 > f.1 { r } else { f }),
            (f, r) => f.or(r),
        }
    }
}

fn stronger(a: Option<(PersonId, f32)>, b: Option<(PersonId, f32)>) -> Option<(PersonId, f32)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if better(y, Some(x)) { y } else { x }),
        (x, y) => x.or(y),
    }
}

/// The best seed face and the best reference for `query`, skipping `rejected` people.
pub fn best_evidence(seeds: &Seeds, query: &[f32], rejected: &[PersonId]) -> Evidence {
    let mut e = Evidence::default();
    for (i, p) in seeds.people.iter().enumerate() {
        if rejected.contains(p) {
            continue;
        }
        let s = dot(seeds.vecs.row(i), query);
        if !s.is_finite() {
            continue;
        }
        let slot = if seeds.is_reference(i) {
            &mut e.reference
        } else {
            &mut e.face
        };
        if better((*p, s), *slot) {
            *slot = Some((*p, s));
        }
    }
    e
}

/// The most similar seed's person and similarity (faces and references alike),
/// skipping `rejected` people.
pub fn best_match(seeds: &Seeds, query: &[f32], rejected: &[PersonId]) -> Option<(PersonId, f32)> {
    let mut best: Option<(PersonId, f32)> = None;
    for (i, p) in seeds.people.iter().enumerate() {
        if rejected.contains(p) {
            continue;
        }
        let s = dot(seeds.vecs.row(i), query);
        if s.is_finite() && better((*p, s), best) {
            best = Some((*p, s));
        }
    }
    best
}

/// What recognition decides for an unassigned face.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Decision {
    /// No person is similar enough.
    Unknown,
    /// Suggest the person with this similarity.
    Suggest(PersonId, f32),
    /// Confirm automatically (similarity ≥ `auto_confirm_threshold`).
    AutoConfirm(PersonId, f32),
}

/// Applies the thresholds to the evidence: an automatic confirmation needs a seed
/// face at or above `auto_confirm_threshold` that is also the overall best match (a
/// reference may confirm the same person's case, never decide it alone); otherwise
/// the overall best match at or above `match_threshold` is suggested.
pub fn decide_evidence(e: &Evidence, t: &Thresholds) -> Decision {
    let Some(best) = e.best() else {
        return Decision::Unknown;
    };
    if let Some((fp, fs)) = e.face
        && fp == best.0
        && t.auto_confirm_threshold.is_some_and(|a| fs >= a)
    {
        return Decision::AutoConfirm(fp, fs);
    }
    if best.1 >= t.match_threshold {
        Decision::Suggest(best.0, best.1)
    } else {
        Decision::Unknown
    }
}

/// Applies the thresholds to a best match.
pub fn decide(best: Option<(PersonId, f32)>, t: &Thresholds) -> Decision {
    match best {
        Some((p, s)) if t.auto_confirm_threshold.is_some_and(|a| s >= a) => {
            Decision::AutoConfirm(p, s)
        }
        Some((p, s)) if s >= t.match_threshold => Decision::Suggest(p, s),
        _ => Decision::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(x: f32, y: f32) -> [f32; 2] {
        let n = (x * x + y * y).sqrt();
        [x / n, y / n]
    }

    #[test]
    fn nearest_seed_wins_and_rejections_are_skipped() {
        let mut s = Seeds::new(2);
        s.push(PersonId(1), &unit(1.0, 0.0));
        s.push(PersonId(2), &unit(0.0, 1.0));
        s.push(PersonId(1), &unit(1.0, 0.2));
        let q = unit(1.0, 0.1);
        let (p, sim) = best_match(&s, &q, &[]).unwrap();
        assert_eq!(p, PersonId(1));
        assert!(sim > 0.99);
        let (p, _) = best_match(&s, &q, &[PersonId(1)]).unwrap();
        assert_eq!(p, PersonId(2));
        assert!(best_match(&s, &q, &[PersonId(1), PersonId(2)]).is_none());
        assert_eq!(
            s.subset(&BTreeSet::from([PersonId(2)])).people,
            vec![PersonId(2)]
        );
    }

    #[test]
    fn references_suggest_but_never_auto_confirm_alone() {
        let t = Thresholds {
            match_threshold: 0.5,
            auto_confirm_threshold: Some(0.8),
            cluster_threshold: 0.5,
        };
        let mut s = Seeds::new(2);
        s.push_reference(PersonId(1), &unit(1.0, 0.0));
        s.push(PersonId(2), &unit(0.0, 1.0));
        let q = unit(1.0, 0.05);
        let e = best_evidence(&s, &q, &[]);
        assert_eq!(e.reference.map(|r| r.0), Some(PersonId(1)));
        assert_eq!(e.face.map(|f| f.0), Some(PersonId(2)));
        // A near-identical reference only suggests.
        assert!(matches!(
            decide_evidence(&e, &t),
            Decision::Suggest(PersonId(1), _)
        ));
        // A seed face of the same person at the auto threshold confirms.
        s.push(PersonId(1), &unit(1.0, 0.1));
        let e = best_evidence(&s, &q, &[]);
        assert!(matches!(
            decide_evidence(&e, &t),
            Decision::AutoConfirm(PersonId(1), _)
        ));
        // A seed face above the auto threshold loses to a more similar reference of
        // another person: suggestion of the reference's person.
        let mut s = Seeds::new(2);
        s.push_reference(PersonId(3), &unit(1.0, 0.0));
        s.push(PersonId(4), &unit(1.0, 0.3));
        let e = best_evidence(&s, &unit(1.0, 0.0), &[]);
        assert!(matches!(
            decide_evidence(&e, &t),
            Decision::Suggest(PersonId(3), _)
        ));
        // Subsets keep the kind.
        let sub = s.subset(&BTreeSet::from([PersonId(3)]));
        assert_eq!(sub.reference, vec![true]);
        // Rejected people are skipped for both kinds.
        let e = best_evidence(&s, &unit(1.0, 0.0), &[PersonId(3), PersonId(4)]);
        assert_eq!(e, Evidence::default());
        assert_eq!(decide_evidence(&e, &t), Decision::Unknown);
    }

    #[test]
    fn thresholds() {
        let t = Thresholds {
            match_threshold: 0.5,
            auto_confirm_threshold: Some(0.8),
            cluster_threshold: 0.5,
        };
        assert_eq!(decide(Some((PersonId(1), 0.4)), &t), Decision::Unknown);
        assert_eq!(
            decide(Some((PersonId(1), 0.5)), &t),
            Decision::Suggest(PersonId(1), 0.5)
        );
        assert_eq!(
            decide(Some((PersonId(1), 0.85)), &t),
            Decision::AutoConfirm(PersonId(1), 0.85)
        );
        let no_auto = Thresholds {
            auto_confirm_threshold: None,
            ..t
        };
        assert_eq!(
            decide(Some((PersonId(1), 0.99)), &no_auto),
            Decision::Suggest(PersonId(1), 0.99)
        );
        assert_eq!(decide(None, &t), Decision::Unknown);
    }
}
