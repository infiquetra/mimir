//! The playbook: ways of flying that carry over between ships.

use super::plans::Play;

const fn play(free: (usize, f64), tight: (usize, f64), rest: [f64; 9]) -> Play {
    Play { free, tight, rest }
}

/// Written by hand from common practice. Every search starts from these and
/// improves them for the two ships at hand. A set learned from 360 other pairs
/// of ships was tried in its place and did no better on hulls it had not seen,
/// so it is not here.
pub const STARTS: [Play; 18] = [
    // Close in and circle under the guns.
    play(
        (0, 1.0),
        (0, 1.0),
        [1.0, 1.0, 0.25, 0.0, 0.1, 0.3, 0.8, 0.7, 0.8],
    ),
    play(
        (0, 1.0),
        (0, 1.0),
        [1.0, 1.0, 0.55, 0.0, 0.1, 0.3, 0.8, 0.7, 0.8],
    ),
    play(
        (0, 1.5),
        (0, 1.5),
        [0.0, 1.0, 0.50, 0.0, 0.1, 0.3, 0.8, 0.7, 0.8],
    ),
    play(
        (0, 0.6),
        (0, 0.6),
        [1.0, 0.7, 0.25, 0.0, 0.9, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (0, 1.0),
        (0, 1.0),
        [1.0, 1.0, 0.40, 0.0, 0.1, 0.3, 0.8, 0.7, 0.35],
    ),
    // Edge of the scrambler.
    play(
        (3, 0.85),
        (3, 0.85),
        [1.0, 0.8, 0.25, 0.5, 0.1, 0.3, 0.8, 0.7, 0.8],
    ),
    play(
        (3, 0.85),
        (3, 0.85),
        [1.0, 0.8, 0.25, 0.8, 0.9, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (3, 0.55),
        (3, 0.55),
        [0.5, 0.9, 0.35, 0.2, 0.1, 0.3, 0.8, 0.7, 0.8],
    ),
    // Stay outside theirs.
    play(
        (4, 1.25),
        (4, 1.4),
        [1.0, 0.7, 0.20, 0.9, 0.1, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (4, 1.6),
        (4, 2.0),
        [1.0, 0.7, 0.20, 0.9, 0.1, 0.2, 0.8, 0.7, 0.4],
    ),
    play(
        (4, 1.6),
        (4, 2.0),
        [1.0, 0.7, 0.20, 0.9, 0.9, 0.1, 0.8, 0.7, 0.8],
    ),
    // Edge of the warp disruptor.
    play(
        (5, 0.85),
        (5, 0.85),
        [1.0, 0.8, 0.20, 0.9, 0.1, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (5, 0.85),
        (5, 1.0),
        [1.0, 0.8, 0.20, 0.9, 0.9, 0.1, 0.8, 0.7, 0.35],
    ),
    // By weapon reach.
    play(
        (1, 0.8),
        (1, 0.8),
        [1.0, 0.8, 0.30, 0.7, 0.1, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (1, 0.45),
        (1, 0.45),
        [1.0, 0.8, 0.30, 0.5, 0.1, 0.2, 0.8, 0.7, 0.8],
    ),
    play(
        (2, 1.3),
        (2, 1.3),
        [1.0, 0.8, 0.30, 0.9, 0.1, 0.2, 0.8, 0.7, 0.4],
    ),
    play(
        (1, 1.0),
        (0, 1.0),
        [1.0, 0.8, 0.30, 0.8, 0.1, 0.3, 0.8, 0.7, 0.3],
    ),
    // Do not take the fight.
    play(
        (5, 2.0),
        (5, 1.4),
        [0.5, 1.0, 0.30, 0.9, 0.1, 0.1, 0.8, 0.7, 0.02],
    ),
];
