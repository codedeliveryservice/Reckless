use std::{ffi, mem, ptr, sync::atomic::Ordering};

use crate::{
    bindings::{
        TB_BLESSED_LOSS, TB_CURSED_WIN, TB_DRAW, TB_LARGEST, TB_LOSS, TB_MAX_MOVES, TB_WIN, TbRootMove, TbRootMoves,
        tb_get_file_counters, tb_init, tb_probe_root_dtz, tb_probe_root_wdl, tb_probe_wdl,
    },
    board::{Board, NullBoardObserver},
    thread::{RootMove, ThreadData},
    types::{Color, MAX_PLY, PieceType, Score},
};

#[derive(Debug, Eq, PartialEq)]
pub enum GameOutcome {
    Win,
    Loss,
    Draw,
}

static mut SIZE: usize = 0;

pub fn initialize(path: &str) -> Option<usize> {
    let cpath = ffi::CString::new(path).ok()?;

    unsafe {
        tb_init(cpath.as_ptr());
        SIZE = TB_LARGEST as usize;

        let counters = tb_get_file_counters();

        let num_wdl = *counters.wdl;
        let num_dtm = *counters.dtm;
        let num_dtz = *counters.dtz;

        if num_wdl > 0 || num_dtm > 0 || num_dtz > 0 {
            println!("info string Found {} WDL, {} DTM and {} DTZ tablebase files.", num_wdl, num_dtm, num_dtz);
        }
    };

    match size() {
        0 => None,
        _ => Some(size()),
    }
}

pub fn size() -> usize {
    unsafe { SIZE }
}

pub fn probe(board: &Board, rule50: bool) -> Option<GameOutcome> {
    let ep_square = tb_en_passant_square(board);

    let code = unsafe {
        tb_probe_wdl(
            board.colors(Color::White).0,
            board.colors(Color::Black).0,
            board.pieces(PieceType::King).0,
            board.pieces(PieceType::Queen).0,
            board.pieces(PieceType::Rook).0,
            board.pieces(PieceType::Bishop).0,
            board.pieces(PieceType::Knight).0,
            board.pieces(PieceType::Pawn).0,
            0,
            0,
            ep_square,
            board.side_to_move() == Color::White,
        )
    };

    wdl_to_outcome(code, rule50)
}

/// A cursed win (blessed loss) is a win (loss) only if the 50-move rule is ignored,
/// so it counts as one only when `rule50` is off. Otherwise it is left to the search.
fn wdl_to_outcome(code: u32, rule50: bool) -> Option<GameOutcome> {
    match code {
        TB_WIN => Some(GameOutcome::Win),
        TB_LOSS => Some(GameOutcome::Loss),
        TB_DRAW => Some(GameOutcome::Draw),
        TB_CURSED_WIN if !rule50 => Some(GameOutcome::Win),
        TB_BLESSED_LOSS if !rule50 => Some(GameOutcome::Loss),
        _ => None,
    }
}

pub fn rank_rootmoves(td: &mut ThreadData) {
    let mut rootmoves_in_c: mem::MaybeUninit<TbRootMoves> = mem::MaybeUninit::uninit();
    let ep_square = tb_en_passant_square(&td.board);
    let rule50 = td.shared.syzygy_50_move_rule.load(Ordering::Relaxed);

    unsafe {
        let tb_ptr = rootmoves_in_c.as_mut_ptr();

        (*tb_ptr).size = td.root_moves.len().min(TB_MAX_MOVES as usize) as u32;

        for (i, root_move) in td.root_moves.iter().enumerate() {
            if i >= TB_MAX_MOVES as usize {
                break;
            }

            let c_move_ptr = (*tb_ptr).moves.as_mut_ptr().add(i);
            ptr::write(
                c_move_ptr,
                TbRootMove {
                    move_: root_move.mv.to_tb_move(),
                    pv: [0; MAX_PLY],
                    pvSize: 0,
                    tbScore: 0,
                    tbRank: 0,
                },
            );
        }

        // Helper to copy back from C struct and sort
        let update_rootmoves = |root_moves: &mut Vec<RootMove>, c_rootmoves: &TbRootMoves| {
            for i in c_rootmoves.moves.iter().take(c_rootmoves.size as usize) {
                let tb_move = i.move_;
                if let Some(rm) = root_moves.iter_mut().find(|rm| rm.mv.to_tb_move() == tb_move) {
                    rm.tb_score = i.tbScore;
                    rm.tb_rank = i.tbRank;
                }
            }
            root_moves.sort_by_key(|rm| std::cmp::Reverse(rm.tb_rank));
        };

        let dtz_success = tb_probe_root_dtz(
            td.board.colors(Color::White).0,
            td.board.colors(Color::Black).0,
            td.board.pieces(PieceType::King).0,
            td.board.pieces(PieceType::Queen).0,
            td.board.pieces(PieceType::Rook).0,
            td.board.pieces(PieceType::Bishop).0,
            td.board.pieces(PieceType::Knight).0,
            td.board.pieces(PieceType::Pawn).0,
            td.board.fiftymove_clock() as u32,
            0,
            ep_square,
            td.board.side_to_move() == Color::White,
            td.board.has_repeated(),
            rule50,
            tb_ptr,
        );

        if dtz_success != 0 {
            let c_rootmoves: &TbRootMoves = &*tb_ptr;
            update_rootmoves(&mut td.root_moves, c_rootmoves);
            td.shared.stop_probing_tb.store(true, Ordering::Relaxed);
            td.shared.root_in_tb.store(true, Ordering::Relaxed);
            return;
        }

        // fallback to wdl
        let wdl_success = tb_probe_root_wdl(
            td.board.colors(Color::White).0,
            td.board.colors(Color::Black).0,
            td.board.pieces(PieceType::King).0,
            td.board.pieces(PieceType::Queen).0,
            td.board.pieces(PieceType::Rook).0,
            td.board.pieces(PieceType::Bishop).0,
            td.board.pieces(PieceType::Knight).0,
            td.board.pieces(PieceType::Pawn).0,
            td.board.fiftymove_clock() as u32,
            0,
            ep_square,
            td.board.side_to_move() == Color::White,
            rule50,
            tb_ptr,
        );

        if wdl_success != 0 {
            let c_rootmoves: &TbRootMoves = &*tb_ptr;
            update_rootmoves(&mut td.root_moves, c_rootmoves);
            td.shared.root_in_tb.store(true, Ordering::Relaxed);

            // Keep probing in search if DTZ is not available and we are winning
            td.shared.stop_probing_tb.store(td.root_moves[0].tb_score <= Score::ZERO, Ordering::Relaxed);
        }
    }
}

pub fn normalize_draw_ranks(td: &mut ThreadData) {
    if !td.shared.root_in_tb.load(Ordering::Relaxed) {
        return;
    }

    for i in 0..td.root_moves.len() {
        let mv = td.root_moves[i].mv;
        td.board.make_move(mv, &mut NullBoardObserver);
        let draw = td.board.is_draw(1);
        td.board.undo_move(mv);
        if draw {
            td.root_moves[i].tb_rank = 0;
            td.root_moves[i].tb_score = Score::ZERO;
        }
    }

    td.root_moves.sort_by_key(|rm| std::cmp::Reverse(rm.tb_rank));
}

const fn tb_en_passant_square(board: &Board) -> u32 {
    board.en_passant() as u32 & 0x3F
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::TB_RESULT_FAILED;

    #[test]
    fn wdl_with_50_move_rule() {
        assert_eq!(wdl_to_outcome(TB_WIN, true), Some(GameOutcome::Win));
        assert_eq!(wdl_to_outcome(TB_CURSED_WIN, true), None);
        assert_eq!(wdl_to_outcome(TB_DRAW, true), Some(GameOutcome::Draw));
        assert_eq!(wdl_to_outcome(TB_BLESSED_LOSS, true), None);
        assert_eq!(wdl_to_outcome(TB_LOSS, true), Some(GameOutcome::Loss));
        assert_eq!(wdl_to_outcome(TB_RESULT_FAILED, true), None);
    }

    #[test]
    fn wdl_without_50_move_rule() {
        assert_eq!(wdl_to_outcome(TB_WIN, false), Some(GameOutcome::Win));
        assert_eq!(wdl_to_outcome(TB_CURSED_WIN, false), Some(GameOutcome::Win));
        assert_eq!(wdl_to_outcome(TB_DRAW, false), Some(GameOutcome::Draw));
        assert_eq!(wdl_to_outcome(TB_BLESSED_LOSS, false), Some(GameOutcome::Loss));
        assert_eq!(wdl_to_outcome(TB_LOSS, false), Some(GameOutcome::Loss));
        assert_eq!(wdl_to_outcome(TB_RESULT_FAILED, false), None);
    }
}
