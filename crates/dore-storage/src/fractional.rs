//! Fractional ordering math for `PLAYLIST_ITEMS.position_order`.
//!
//! Allows inserting or reordering tracks in O(1) without renumbering every row,
//! automatically falling back to clean integer-spaced rebalancing when gap precision drops below
//! [`REBALANCE_EPSILON`].

/// Default step between freshly spaced playlist items (`1024.0` gives ~50+ repeated mid-insertions
/// between adjacent items before rebalancing is ever needed).
pub const ORDER_STEP: f64 = 1024.0;

/// Minimum allowed difference between two adjacent fractional orders before rebalancing.
pub const REBALANCE_EPSILON: f64 = 1e-6;

/// Computes a new fractional `position_order` strictly between `prev` and `next`.
///
/// Returns `None` if `prev` and `next` are too close (or out of order) and the playlist should be
/// rebalanced via [`rebalance_orders`].
#[must_use]
pub fn order_between(prev: Option<f64>, next: Option<f64>) -> Option<f64> {
    match (prev, next) {
        (None, None) => Some(ORDER_STEP),
        (Some(p), None) => {
            if !p.is_finite() {
                return None;
            }
            let candidate = p + ORDER_STEP;
            if candidate.is_finite() && candidate > p {
                Some(candidate)
            } else {
                None
            }
        }
        (None, Some(n)) => {
            if !n.is_finite() {
                return None;
            }
            let candidate = if n > ORDER_STEP {
                n - ORDER_STEP
            } else {
                n * 0.5
            };
            if candidate.is_finite() && candidate < n && (n - candidate) >= REBALANCE_EPSILON {
                Some(candidate)
            } else {
                None
            }
        }
        (Some(p), Some(n)) => {
            if !p.is_finite() || !n.is_finite() || n <= p {
                return None;
            }
            let gap = n - p;
            if gap < REBALANCE_EPSILON * 2.0 {
                return None;
            }
            let mid = p + gap * 0.5;
            if mid > p && mid < n { Some(mid) } else { None }
        }
    }
}

/// Generates evenly spaced strictly increasing fractional positions (`1024.0, 2048.0, ...`).
#[must_use]
pub fn rebalance_orders(count: usize) -> Vec<f64> {
    (0..count).map(|idx| ((idx + 1) as f64) * ORDER_STEP).collect()
}

/// Computes the target fractional position when moving an item inside an ordered list of positions
/// from `from` to `to`, or returns `None` when the list must be rebalanced.
#[must_use]
pub fn order_for_move(existing_orders: &[f64], from: usize, to: usize) -> Option<f64> {
    let len = existing_orders.len();
    if len == 0 || from >= len || to >= len {
        return None;
    }
    if from == to {
        return existing_orders.get(from).copied();
    }

    // Remove `from` conceptually, then inspect the neighbors around insertion slot `to`.
    let remaining: Vec<f64> = existing_orders
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != from)
        .map(|(_, &ord)| ord)
        .collect();

    let prev = if to == 0 {
        None
    } else {
        remaining.get(to.saturating_sub(1)).copied()
    };
    let next = remaining.get(to).copied();
    order_between(prev, next)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn order_between_handles_edge_cases_and_rebalance_trigger() {
        assert_eq!(order_between(None, None), Some(ORDER_STEP));
        assert_eq!(order_between(Some(1024.0), None), Some(2048.0));
        assert_eq!(order_between(None, Some(1024.0)), Some(512.0));
        assert_eq!(order_between(Some(1024.0), Some(2048.0)), Some(1536.0));
        // Too narrow -> trigger rebalance
        assert_eq!(order_between(Some(1.0), Some(1.0 + 1e-9)), None);
        assert_eq!(order_between(Some(5.0), Some(4.0)), None);
    }

    proptest! {
        #[test]
        fn repeated_random_moves_always_preserve_strict_ordering(
            initial_len in 2usize..25,
            moves in prop::collection::vec((0usize..25, 0usize..25), 1..60)
        ) {
            let mut items: Vec<(usize, f64)> = rebalance_orders(initial_len)
                .into_iter()
                .enumerate()
                .collect();

            for (raw_from, raw_to) in moves {
                let from = raw_from % items.len();
                let to = raw_to % items.len();
                if from == to {
                    continue;
                }

                let current_orders: Vec<f64> = items.iter().map(|(_, o)| *o).collect();
                let moved = items.remove(from);
                items.insert(to, moved);

                if let Some(new_order) = order_for_move(&current_orders, from, to) {
                    items[to].1 = new_order;
                } else {
                    let fresh = rebalance_orders(items.len());
                    for (slot, ord) in items.iter_mut().zip(fresh) {
                        slot.1 = ord;
                    }
                }

                // Verify strict ascending order invariant holds after every single move
                for pair in items.windows(2) {
                    prop_assert!(
                        pair[0].1 < pair[1].1,
                        "order invariant broken: {} >= {}",
                        pair[0].1,
                        pair[1].1
                    );
                }
            }
        }
    }
}
