//! Automated tests for the pacman game core (board task #4).
//!
//! Based on designer's design (board #1):
//!  - maze 28x31, chars: '#' wall, '.' pellet, 'o' power pellet, '-' ghost door
//!  - pellets +10, power pellet +50 + 8s fright, combo multipliers 2/4/8
//!  - ghost eaten +200 (times combo multiplier), life loss on non-frightened
//!    collision, 3 lives, level progression restores pellets and speeds ghosts
//!  - ghost AI picks open direction minimizing distance, never into a wall
//!
//! NOTE: the `core` shim below is the only part that must change once
//! developer lands src/pacman.rs — point it at the real module (e.g.
//! `use gauntlet::pacman::core::*;` or move these tests into
//! src/pacman.rs `#[cfg(test)] mod tests`) and adjust constructor calls.

// ---------------------------------------------------------------------------
// Core shim — REPLACE once src/pacman.rs exists.
// ---------------------------------------------------------------------------
// Placeholder API assumed from the design; rename to match developer's impl.
/*
use pacman::core::{
    Maze, Game, Dir, GhostKind,
    DIRS, // [Up, Down, Left, Right] or similar
};
*/

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

/// A tiny maze for deterministic tests (walls around the edge, open interior).
/// Real maze is 28x31; tests of maze parsing use the real one.
fn tiny_maze() -> &'static str {
    "##########\n\
     #........#\n\
     #........#\n\
     #........#\n\
     ##########"
}

/// Maze with a power pellet and a ghost, for fright/combo tests.
fn fright_maze() -> &'static str {
    "##########\n\
     #o.......#\n\
     #....#...#\n\
     #........#\n\
     ##########"
}

// ---------------------------------------------------------------------------
// Maze tests
// ---------------------------------------------------------------------------

#[test]
fn maze_parses_expected_width() {
    // TODO(core): Maze::new(REAL_MAZE) — 28 columns for every row.
    // assert!(maze.width() == 28);
    // assert!(maze.rows().all(|r| r.len() == 28));
}

#[test]
fn maze_parses_expected_height_and_content() {
    // TODO(core): real maze is 31 rows tall.
    // assert_eq!(maze.height(), 31);
    // assert!(maze.is_wall(x, y) / maze.is_open(x, y) behave per the maze string);
}

#[test]
fn maze_counts_pellets() {
    // TODO(core): count of '.' + 'o' equals total collectibles.
    // assert_eq!(maze.pellet_count(), expected);
    // Power pellets ('o') counted separately: expect 4 in the classic maze.
}

// ---------------------------------------------------------------------------
// Movement tests
// ---------------------------------------------------------------------------

#[test]
fn pacman_cannot_move_into_wall() {
    // TODO(core):
    // 1. place pacman adjacent to a wall, request dir into the wall,
    //    tick enough time to cross a cell boundary,
    // 2. assert pacman's cell is unchanged and velocity is zeroed/blocked.
}

#[test]
fn pacman_moves_through_open_cell() {
    // TODO(core): place pacman in open corridor, request dir, tick,
    // assert position advanced toward the next cell.
}

// ---------------------------------------------------------------------------
// Pellet tests
// ---------------------------------------------------------------------------

#[test]
fn eating_pellet_removes_it_and_scores_10() {
    // TODO(core):
    // 1. pacman starts on/near a '.',
    // 2. tick until the cell is entered,
    // 3. assert score == 10 and the cell is no longer a pellet.
}

#[test]
fn eating_power_pellet_scores_50_and_frightens_ghosts() {
    // TODO(core):
    // 1. pacman eats an 'o',
    // 2. assert score += 50,
    // 3. assert every ghost is in frightened state,
    // 4. tick past fright duration (8s) and assert fright is over.
}

// ---------------------------------------------------------------------------
// Ghost tests
// ---------------------------------------------------------------------------

#[test]
fn eating_frightened_ghost_scores_200() {
    // TODO(core): frighten ghosts, collide pacman with one,
    // assert score += 200 (base, first in combo) and ghost is eaten
    // (returns to pen / eyes-only state).
}

#[test]
fn combo_multiplier_doubles_each_ghost() {
    // TODO(core): eat 4 frightened ghosts in one fright window:
    // scores must be 200, 400, 800, 1600 (combo 2/4/8 -> x1,x2,x4,x8).
    // After fright ends, next ghost eaten scores base 200 again.
}

#[test]
fn colliding_with_non_frightened_ghost_loses_a_life() {
    // TODO(core):
    // 1. assert lives == 3 at start,
    // 2. collide with a normal ghost,
    // 3. assert lives == 2 and a respawn/level-reset happens,
    // 4. repeat until lives == 0 -> game over state.
}

#[test]
fn ghost_ai_never_picks_a_wall_when_open_dirs_exist() {
    // TODO(core): seeded RNG (xorshift, seed fixed e.g. 42),
    // run N steps (e.g. 10_000) of ghost movement in the real maze;
    // after each step assert the ghost's new cell is not a wall,
    // and if the ghost had >=1 open neighbour it did not stop/turn into a wall.
}

#[test]
fn ghost_ai_prefers_shorter_distance() {
    // TODO(core): with a deterministic setup where only two open dirs
    // exist and one is closer to the target cell, assert the ghost picks
    // the closer one (ties broken per implementation, check both orders).
}

// ---------------------------------------------------------------------------
// Level progression
// ---------------------------------------------------------------------------

#[test]
fn level_clears_when_all_pellets_eaten() {
    // TODO(core): eat every pellet (helper: clear maze directly or teleport
    // pacman cell-by-cell), assert state becomes LevelClear and level
    // increments; pellets are restored; ghost speed increases by 0.25 c/s
    // (capped at +2).
}

#[test]
fn ghost_speed_cap() {
    // TODO(core): advance many levels; assert speed bonus never exceeds +2.0.
}

// ---------------------------------------------------------------------------
// Skeleton guard
// ---------------------------------------------------------------------------

#[test]
fn placeholder_skeleton_compiles() {
    // Keeps the file green until developer lands the core; delete this test
    // once the shim is wired up.
    assert!(true);
}