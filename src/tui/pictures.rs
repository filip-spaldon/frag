//! Pictures between the rows of text, for terminals that draw them (the kitty graphics protocol with placeholders).
//! Each cell of a picture is a character that names its image, row and column, so it scrolls and clips as text does.

use super::theme;
use crate::crew::images;
use crate::host::colors;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::cell::RefCell;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const CELL: char = '\u{10EEEE}';
/// The protocol's signs for the numbers from 0 on.
const NUMBERS: [char; 24] = ['\u{305}', '\u{30D}', '\u{30E}', '\u{310}', '\u{312}', '\u{33D}', '\u{33E}', '\u{33F}', '\u{346}', '\u{34A}', '\u{34B}', '\u{34C}',
    '\u{350}', '\u{351}', '\u{352}', '\u{357}', '\u{35B}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}'];
const COLUMNS: u32 = NUMBERS.len() as u32;
const ROWS: u32 = 7;
/// Bytes of one part of an image on its way to the terminal.
const PART: usize = 4096;

struct Picture {
    path: PathBuf,
    /// Its columns and rows; none when it cannot be drawn.
    size: Option<(u32, u32)>,
    wanted: bool,
    sent: bool,
}

#[derive(Default)]
struct Pictures {
    on: bool,
    /// Width and height of a cell of the terminal in pixels.
    cell: Option<(u32, u32)>,
    /// The id of an image is its place here and one.
    known: Vec<Picture>,
}

thread_local! { static PICTURES: RefCell<Pictures> = RefCell::default(); }

/// Before a frame is drawn.
pub(super) fn begin() {
    let size = crossterm::terminal::window_size().ok();
    let cell = size.filter(|size| size.columns > 0 && size.rows > 0).map(|size| (u32::from(size.width / size.columns), u32::from(size.height / size.rows)));
    PICTURES.with_borrow_mut(|all| {
        all.on = colors::draws_pictures();
        all.cell = cell.filter(|(width, height)| *width > 0 && *height > 0);
    });
}

/// The terminal has another screen now, without the images it got.
pub(super) fn forget() { PICTURES.with_borrow_mut(|all| for picture in &mut all.known { picture.sent = false; }); }

/// As many columns and rows as keep the picture's shape.
fn fit((width, height): (u32, u32), (cell_w, cell_h): (u32, u32)) -> (u32, u32) {
    let (box_w, box_h) = (u64::from(COLUMNS * cell_w), u64::from(ROWS * cell_h));
    let (width, height) = (u64::from(width), u64::from(height));
    let (width, height) = if width * box_h > height * box_w { (box_w, height * box_w / width) } else { (width * box_h / height, box_h) };
    let cells = |pixels: u64, cell: u32, most: u32| (pixels.div_ceil(u64::from(cell)) as u32).clamp(1, most);
    (cells(width, cell_w, COLUMNS), cells(height, cell_h, ROWS))
}

/// The image in a frame. None where it cannot be drawn.
pub(super) fn framed(path: &Path, width: usize) -> Option<Vec<Line<'static>>> {
    if width < COLUMNS as usize + 2 { return None; }
    let (id, (columns, rows)) = PICTURES.with_borrow_mut(|all| {
        if !all.on { return None; }
        let at = all.known.iter().position(|known| known.path == path).or_else(|| {
            if all.known.len() == usize::from(u8::MAX) { return None; }
            let size = images::png_size(path).map(|size| fit(size, all.cell.unwrap_or((1, 2))));
            all.known.push(Picture { path: path.to_owned(), size, wanted: false, sent: false });
            Some(all.known.len() - 1)
        })?;
        Some((at as u8 + 1, all.known[at].size?))
    })?;
    let edge = |left: &str, right: &str| Line::styled(format!("{left}{}{right}", "─".repeat(columns as usize)), theme::line());
    let mut lines = vec![edge("╭", "╮")];
    for row in &NUMBERS[..rows as usize] {
        let cells: String = NUMBERS[..columns as usize].iter().flat_map(|column| [CELL, *row, *column]).collect();
        // The color is no color but the id.
        let cells = Span::styled(cells, Style::new().fg(Color::Indexed(id)));
        lines.push(Line::from(vec![Span::styled("│", theme::line()), cells, Span::styled("│", theme::line())]));
    }
    lines.push(edge("╰", "╯"));
    Some(lines)
}

/// The image a line has a part of.
fn image_of(line: &Line) -> Option<u8> {
    line.spans.iter().find_map(|span| match span.style.fg { Some(Color::Indexed(id)) if span.content.starts_with(CELL) => Some(id), _ => None })
}

pub(super) fn is_part(line: &Line) -> bool { image_of(line).is_some() }

/// The line is in sight, so the terminal needs its image.
pub(super) fn show(line: &Line) {
    let Some(id) = image_of(line) else { return };
    PICTURES.with_borrow_mut(|all| if let Some(picture) = all.known.get_mut(usize::from(id) - 1) { picture.wanted = true; });
}

/// Gives the terminal the images in sight that it does not have.
pub(super) fn send(out: &mut impl Write) -> io::Result<()> {
    PICTURES.with_borrow_mut(|all| {
        for (at, picture) in all.known.iter_mut().enumerate() {
            if !std::mem::take(&mut picture.wanted) || picture.sent { continue; }
            picture.sent = true;
            let (Some(size), Ok((_, data))) = (picture.size, images::data(&picture.path)) else { continue };
            write_image(out, at + 1, size, &data)?;
        }
        out.flush()
    })
}

fn write_image(out: &mut impl Write, id: usize, (columns, rows): (u32, u32), data: &str) -> io::Result<()> {
    let mut parts = data.as_bytes().chunks(PART).peekable();
    let mut head = format!("a=T,U=1,f=100,i={id},c={columns},r={rows},");
    while let Some(part) = parts.next() {
        write!(out, "\x1b_G{head}q=2,m={};", u8::from(parts.peek().is_some()))?;
        out.write_all(part)?;
        out.write_all(b"\x1b\\")?;
        head.clear();
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn turn_on(on: bool) { PICTURES.with_borrow_mut(|all| *all = Pictures { on, cell: Some((10, 20)), known: Vec::new() }); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_keeps_its_shape() {
        let cell = (10, 20);
        assert_eq!(fit((1920, 1080), cell), (24, 7));
        assert_eq!(fit((100, 1000), cell), (2, 7));
        assert_eq!(fit((4000, 100), cell), (24, 1));
        assert_eq!(fit((1, 1), cell), (14, 7));
    }

    #[test]
    fn an_image_goes_out_in_parts_and_once() {
        let mut out = Vec::new();
        write_image(&mut out, 3, (24, 7), &"A".repeat(PART + 1)).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("\x1b_Ga=T,U=1,f=100,i=3,c=24,r=7,q=2,m=1;AAAA"));
        assert!(out.ends_with("\x1b\\\x1b_Gq=2,m=0;A\x1b\\"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        std::fs::write(&path, [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x07\x80\0\0\x04\x38".as_slice(), &[0; 9]].concat()).unwrap();
        turn_on(false);
        assert!(framed(&path, 80).is_none());
        turn_on(true);
        let lines = framed(&path, 80).unwrap();
        assert_eq!(lines.len(), 9);
        assert!(!is_part(&lines[0]) && is_part(&lines[1]));
        assert!(lines.iter().all(|line| line.width() == 26));
        assert!(framed(&path, 20).is_none() && framed(&dir.path().join("none.png"), 80).is_none());
        let sent = |out: &mut Vec<u8>| { out.clear(); send(out).unwrap(); !out.is_empty() };
        let mut out = Vec::new();
        assert!(!sent(&mut out), "not in sight");
        show(&lines[1]);
        assert!(sent(&mut out));
        show(&lines[1]);
        assert!(!sent(&mut out), "the terminal has it");
        forget();
        show(&lines[1]);
        assert!(sent(&mut out));
        turn_on(false);
    }
}
