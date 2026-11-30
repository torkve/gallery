//! Embedding vectors: storage encoding (`face_embeddings.vec`, little-endian `f32`),
//! normalisation and exact cosine nearest-neighbour search.
//!
//! Search is brute force over a dense row-major matrix of L2-normalised vectors, so
//! cosine similarity is a dot product. The inner loop keeps eight independent
//! accumulators so the compiler vectorises it without `unsafe` or target features;
//! `examples/faces_bench.rs` measures it (see the crate docs for the numbers).

/// A dense row-major matrix of unit vectors of one dimension.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Matrix {
    dim: usize,
    data: Vec<f32>,
}

impl Matrix {
    /// An empty matrix of `dim`-dimensional rows.
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            data: Vec::new(),
        }
    }

    /// Row dimension.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.data.len().checked_div(self.dim).unwrap_or(0)
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Appends a row; `false` (and nothing appended) when its dimension differs.
    pub fn push(&mut self, v: &[f32]) -> bool {
        if v.len() != self.dim || self.dim == 0 {
            return false;
        }
        self.data.extend_from_slice(v);
        true
    }

    /// Row `i`.
    pub fn row(&self, i: usize) -> &[f32] {
        &self.data[i * self.dim..(i + 1) * self.dim]
    }
}

/// Encodes a vector for `face_embeddings.vec`.
pub fn encode(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Decodes `face_embeddings.vec`; `None` when the length is not a multiple of 4 or a
/// value is not finite.
pub fn decode(bytes: &[u8]) -> Option<Vec<f32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let v: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    v.iter().all(|x| x.is_finite()).then_some(v)
}

/// L2-normalises `v` in place; `false` when it is zero or not finite (left unchanged).
pub fn normalize(v: &mut [f32]) -> bool {
    let n: f64 = v
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    if !(n.is_finite() && n > 1e-12) {
        return false;
    }
    for x in v.iter_mut() {
        *x = (f64::from(*x) / n) as f32;
    }
    true
}

/// Dot product with eight independent accumulators (vectorises well).
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f32; 8];
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (x, y) in ca.iter().zip(cb) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        s += x * y;
    }
    s
}

/// Cosine similarity of unit vectors mapped to a `0…1` score for the API and the
/// `faces.score CHECK`: negative similarities become 0, rounding above 1 becomes 1.
pub fn score(sim: f32) -> f32 {
    if sim.is_finite() {
        sim.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// A neighbour: row index in the searched matrix and similarity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Neighbor {
    /// Row index.
    pub index: usize,
    /// Cosine similarity.
    pub sim: f32,
}

/// The `k` most similar rows of `base` to `query` with similarity ≥ `min_sim`,
/// most similar first (ties: lower index first). `skip` excludes one row (the query
/// itself when it is part of `base`).
pub fn top_k(
    base: &Matrix,
    query: &[f32],
    k: usize,
    min_sim: f32,
    skip: Option<usize>,
) -> Vec<Neighbor> {
    top_k_where(base, query, k, min_sim, |i| Some(i) != skip)
}

/// [`top_k`] among the rows for which `keep` holds.
pub fn top_k_where(
    base: &Matrix,
    query: &[f32],
    k: usize,
    min_sim: f32,
    keep: impl Fn(usize) -> bool,
) -> Vec<Neighbor> {
    let mut best: Vec<Neighbor> = Vec::with_capacity(k + 1);
    if k == 0 {
        return best;
    }
    for i in 0..base.len() {
        if !keep(i) {
            continue;
        }
        let sim = dot(base.row(i), query);
        if sim.is_nan() || sim < min_sim {
            continue;
        }
        if best.len() == k && sim <= best[k - 1].sim {
            continue;
        }
        let pos = best.partition_point(|n| n.sim >= sim);
        best.insert(pos, Neighbor { index: i, sim });
        best.truncate(k);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_round_trips() {
        let v = vec![0.5f32, -1.25, 3.0e-7, 1.0];
        let b = encode(&v);
        assert_eq!(b.len(), 16);
        assert_eq!(decode(&b).unwrap(), v);
        assert!(decode(&b[..15]).is_none());
        assert!(decode(&encode(&[f32::NAN])).is_none());
    }

    #[test]
    fn dot_matches_naive() {
        let a: Vec<f32> = (0..131).map(|i| (i as f32 * 0.37).sin()).collect();
        let b: Vec<f32> = (0..131).map(|i| (i as f32 * 0.11).cos()).collect();
        let naive: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((dot(&a, &b) - naive).abs() < 1e-4);
    }

    #[test]
    fn normalize_and_score() {
        let mut v = vec![3.0, 4.0];
        assert!(normalize(&mut v));
        assert!((dot(&v, &v) - 1.0).abs() < 1e-6);
        assert!(!normalize(&mut [0.0, 0.0]));
        assert_eq!(score(1.000_001), 1.0);
        assert_eq!(score(-0.3), 0.0);
        assert_eq!(score(f32::NAN), 0.0);
    }

    #[test]
    fn top_k_orders_and_filters() {
        let mut m = Matrix::new(2);
        for v in [[1.0, 0.0], [0.0, 1.0], [0.8, 0.6], [0.6, 0.8]] {
            assert!(m.push(&v));
        }
        assert!(!m.push(&[1.0]));
        let r = top_k(&m, &[1.0, 0.0], 2, 0.5, None);
        assert_eq!(r.iter().map(|n| n.index).collect::<Vec<_>>(), vec![0, 2]);
        let r = top_k(&m, &[1.0, 0.0], 10, 0.5, Some(0));
        assert_eq!(r.iter().map(|n| n.index).collect::<Vec<_>>(), vec![2, 3]);
    }
}
