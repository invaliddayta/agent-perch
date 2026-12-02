//! Box-drawing and block characters drawn as shapes that fill the whole cell (as xterm.js's
//! custom glyphs do), so tmux borders and pi's boxes join up across rows with any line height.

/// Line weights (left, up, right, down) for U+2500..U+257F: 0 none, 1 light, 2 heavy, 3 double;
/// `.` = not drawn by hand (left to the font).
const LINES: [&str; 8] = [
    "1010202001010202101020200101020210102020010102020011002100120022",
    "1001200110022002011001200210022011002100120022000111012102110112",
    "0212022101220222110121011201110212022201210222021011201110212021",
    "1012201210222022111021101120212012102210122022201111211111212121",
    "1211111212122211122121121122222121222212122222221010202001010202",
    "30300303........0033........3003........0330........3300........",
    "0333........3303........3033........3330........3333001110011100",
    "0110............100001000010000120000200002000021020010220100201",
];

/// The line segments of a box-drawing character.
pub fn lines(c: char) -> Option<[u8; 4]> {
    let i = (c as u32).checked_sub(0x2500)? as usize;
    if i >= 128 {
        return None;
    }
    let s = &LINES[i / 16].as_bytes()[(i % 16) * 4..(i % 16) * 4 + 4];
    if s[0] == b'.' {
        return None;
    }
    Some([s[0] - b'0', s[1] - b'0', s[2] - b'0', s[3] - b'0'])
}

/// A block element as a rectangle in eighths of the cell (x, y, w, h) and its opacity.
pub fn block(c: char) -> Option<(u8, u8, u8, u8, f64)> {
    Some(match c as u32 {
        0x2580 => (0, 0, 8, 4, 1.0),
        n @ 0x2581..=0x2588 => {
            let h = (n - 0x2580) as u8;
            (0, 8 - h, 8, h, 1.0)
        }
        n @ 0x2589..=0x258F => (0, 0, (0x2590 - n) as u8, 8, 1.0),
        0x2590 => (4, 0, 4, 8, 1.0),
        0x2591 => (0, 0, 8, 8, 0.25),
        0x2592 => (0, 0, 8, 8, 0.5),
        0x2593 => (0, 0, 8, 8, 0.75),
        0x2594 => (0, 0, 8, 1, 1.0),
        0x2595 => (7, 0, 1, 8, 1.0),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        assert_eq!(lines('─'), Some([1, 0, 1, 0]));
        assert_eq!(lines('│'), Some([0, 1, 0, 1]));
        assert_eq!(lines('┌'), Some([0, 0, 1, 1]));
        assert_eq!(lines('╯'), Some([1, 1, 0, 0]));
        assert_eq!(lines('┼'), Some([1, 1, 1, 1]));
        assert_eq!(lines('╋'), Some([2, 2, 2, 2]));
        assert_eq!(lines('═'), Some([3, 0, 3, 0]));
        assert_eq!(lines('╬'), Some([3, 3, 3, 3]));
        assert_eq!(lines('╒'), None);
        assert_eq!(lines('a'), None);
        assert_eq!(block('█'), Some((0, 0, 8, 8, 1.0)));
        assert_eq!(block('▄'), Some((0, 4, 8, 4, 1.0)));
        assert_eq!(block('▌'), Some((0, 0, 4, 8, 1.0)));
        assert_eq!(block('▏'), Some((0, 0, 1, 8, 1.0)));
        assert_eq!(block('▁'), Some((0, 7, 8, 1, 1.0)));
    }
}
