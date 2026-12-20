//! Floating layout: restore each client's original geometry, but keep it reachable.

use slab::Slab;

use crate::client::Client;
use crate::util::{clamp_i32, sat_i32, Rect};

pub fn floating_rects(area: Rect, keys: &[usize], clients: &Slab<Client>) -> Vec<Rect> {
    keys.iter()
        // `Slab` indexing panics on a stale key. In the current flow every key
        // is valid (the caller filters with `get`), but a panic here would take
        // down the whole WM session, so degrade to a skip instead.
        .filter_map(|&k| clients.get(k))
        .map(|client| {
            let g = client.floating_geom;
            let w = g.w.min(area.w).max(1);
            let h = g.h.min(area.h).max(1);
            // `w <= area.w` and `h <= area.h`, so the upper bound is >= the
            // lower bound and `clamp_i32` never sees an inverted range.
            // Edge math in i64 so extreme origins/sizes cannot wrap.
            Rect::new(
                clamp_i32(g.x, area.x, sat_i32(area.right() - w as i64)),
                clamp_i32(g.y, area.y, sat_i32(area.bottom() - h as i64)),
                w,
                h,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_offscreen_geometry() {
        let area = Rect::new(0, 20, 1000, 700);
        let mut clients = Slab::new();
        let k = clients.insert(Client::test(1, Rect::new(-500, 9000, 2000, 2000)));
        assert_eq!(
            floating_rects(area, &[k], &clients),
            vec![Rect::new(0, 20, 1000, 700)]
        );
    }

    #[test]
    fn restores_original_size_after_tiling() {
        let area = Rect::new(0, 20, 1000, 700);
        let mut clients = Slab::new();
        let mut client = Client::test(1, Rect::new(100, 100, 320, 240));
        client.geom = Rect::new(0, 20, 500, 680);
        let k = clients.insert(client);
        assert_eq!(
            floating_rects(area, &[k], &clients),
            vec![Rect::new(100, 100, 320, 240)]
        );
    }

    #[test]
    fn stale_keys_are_skipped_without_panic() {
        let area = Rect::new(0, 20, 1000, 700);
        let mut clients = Slab::new();
        let k = clients.insert(Client::test(1, Rect::new(10, 30, 100, 100)));
        // The geometry lies inside `area`, so clamping leaves it untouched.
        // Key 99 does not exist; the old indexing version would panic here.
        assert_eq!(
            floating_rects(area, &[99, k], &clients),
            vec![Rect::new(10, 30, 100, 100)]
        );
    }
}
