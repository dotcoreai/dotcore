//! A block of lines that follows something long-running on process stderr, such as a list of
//! steps with the current one's progress, for example a deployment starting.
//!
//! The block is a title above either step rows (finished steps ticked, the current one marked
//! with its progress text and bar, the rest pending) or a single status line. Its owner feeds it
//! each new content and finishes it with how the work ended, which settles the last content on
//! screen; the final result line is the owner's to print.
//!
//! When stderr is a capable terminal, the block is redrawn in place: each redraw moves the cursor
//! back over the rows drawn last time and clears below, so the block may grow or shrink freely
//! between a status line and a step list. Rows are cut to the terminal's width, so each one takes
//! exactly one screen row. No raw mode or cursor-position query is needed, which keeps Ctrl-C a
//! plain interrupt. Otherwise stderr gets plain lines: one when the step or status changes, and
//! progress only when it crosses another tenth.

use std::io::{self, IsTerminal, Write};

use crossterm::{
    cursor::{MoveToColumn, MoveUp},
    terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
};

use super::{
    bars::progress_cells,
    render::{
        Piece, RenderedLine, Role, Symbols, ansi_line, colors_enabled, plain_text, text_width,
    },
    supports_rich_prompts,
};

/// A block kept current on screen until its owner finishes it.
pub trait LiveBlock {
    /// Shows `content` in place of what the block showed before.
    fn show(&mut self, content: &BlockContent) -> io::Result<()>;

    /// Settles the last content shown as `end` describes and leaves it on screen.
    fn finish(&mut self, end: BlockEnd) -> io::Result<()>;
}

/// Opens a block titled `title` on process stderr: redrawn in place when stderr is a capable
/// terminal, else written as plain lines.
pub fn open_live_block(title: &str) -> Box<dyn LiveBlock> {
    let symbols = Symbols::detect();
    let term = std::env::var_os("TERM");
    if io::stderr().is_terminal() && supports_rich_prompts(term.as_deref()) {
        let colors = colors_enabled(
            true,
            std::env::var_os("NO_COLOR").as_deref(),
            term.as_deref(),
        );
        return Box::new(RedrawnBlock::new(
            Box::new(io::stderr()),
            title,
            symbols,
            colors,
            terminal_width,
        ));
    }
    Box::new(PlainBlock::new(Box::new(io::stderr()), title))
}

/// What a block shows under its title.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockContent {
    /// Ordered steps, the ones before `current` finished.
    Steps {
        /// Every step's label, in order.
        labels: Vec<String>,

        /// The index of the step in progress.
        current: usize,

        /// How far the current step is, when it reports it.
        progress: Option<StepProgress>,
    },

    /// One status label, for work that has no steps at the moment.
    Status(String),
}

impl BlockContent {
    /// The content as one plain line: the current step with its progress, or the status.
    pub fn line(&self) -> String {
        match self {
            Self::Steps {
                labels,
                current,
                progress,
            } => {
                let label = labels.get(*current).cloned().unwrap_or_default();
                match progress {
                    Some(progress) => format!("{label}: {}", progress.text),
                    None => label,
                }
            }
            Self::Status(label) => label.clone(),
        }
    }
}

/// How far the current step is: a sentence, with a percentage when the total is known.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepProgress {
    /// The progress as words, shown as given.
    pub text: String,

    /// How much is done, from 0 to 100, drawn as a bar.
    pub percent: Option<u8>,
}

/// How the work a block follows ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockEnd {
    /// Every step finished.
    Done,

    /// The current step or status failed.
    Failed,

    /// Following stopped before an outcome, such as a timeout or an interrupt; the block keeps
    /// its last content as it was.
    Stopped,
}

/// Lays a block out: the title, then its step rows or its status line, settled by `end` once
/// the work ended.
fn block_lines(
    title: &str,
    content: &BlockContent,
    end: Option<BlockEnd>,
    symbols: Symbols,
) -> Vec<RenderedLine> {
    let marks = Marks::new(symbols);
    let mut lines = vec![vec![piece(Role::Heading, title)]];
    match content {
        BlockContent::Steps {
            labels,
            current,
            progress,
        } => {
            for (index, label) in labels.iter().enumerate() {
                let state = match end {
                    Some(BlockEnd::Done) => RowState::Finished,
                    _ if index < *current => RowState::Finished,
                    _ if index > *current => RowState::Pending,
                    Some(BlockEnd::Failed) => RowState::Failed,
                    _ => RowState::Current,
                };
                let mut line = marks.row(state, label);
                if matches!(state, RowState::Current | RowState::Failed)
                    && let Some(progress) = progress
                {
                    line.push(piece(Role::Hint, &format!("  {}", progress.text)));
                    if state == RowState::Current
                        && let Some(percent) = progress.percent
                    {
                        line.push(piece(Role::Plain, "  "));
                        line.extend(progress_cells(percent, symbols));
                    }
                }
                lines.push(line);
            }
        }
        BlockContent::Status(label) => {
            let state = match end {
                Some(BlockEnd::Done) => RowState::Finished,
                Some(BlockEnd::Failed) => RowState::Failed,
                _ => RowState::Current,
            };
            lines.push(marks.row(state, label));
        }
    }
    lines
}

/// The block's lines as plain text, as the recording terminal keeps them.
pub(super) fn plain_block_lines(
    title: &str,
    content: &BlockContent,
    end: Option<BlockEnd>,
) -> Vec<String> {
    block_lines(title, content, end, Symbols::UNICODE)
        .iter()
        .map(plain_text)
        .map(|line| line.trim_end().to_owned())
        .collect()
}

/// A block redrawn in place on a terminal.
struct RedrawnBlock {
    writer: Box<dyn Write>,
    title: String,
    symbols: Symbols,
    colors: bool,

    /// The terminal's current width in columns, when it can tell.
    width: fn() -> Option<u16>,

    /// The last content shown, which finishing settles.
    content: Option<BlockContent>,

    /// Rows drawn last time, which the next redraw goes back over.
    rows: u16,
}

impl RedrawnBlock {
    fn new(
        writer: Box<dyn Write>,
        title: &str,
        symbols: Symbols,
        colors: bool,
        width: fn() -> Option<u16>,
    ) -> Self {
        Self {
            writer,
            title: title.to_owned(),
            symbols,
            colors,
            width,
            content: None,
            rows: 0,
        }
    }

    fn redraw(&mut self, content: &BlockContent, end: Option<BlockEnd>) -> io::Result<()> {
        let lines = block_lines(&self.title, content, end, self.symbols);
        // A row as wide as the terminal would wrap into two, so rows stop one column short.
        let width = usize::from((self.width)().unwrap_or(80).max(2) - 1);

        crossterm::queue!(self.writer, BeginSynchronizedUpdate)?;
        if self.rows > 0 {
            // Echoed input such as `^C` moves the cursor right, and going up keeps the column, so
            // the redraw returns to the first column first. Without raw mode or echo turned off,
            // an Enter typed meanwhile moves the cursor down a row, which the redraw can't tell,
            // just as a window narrowed meanwhile can wrap rows it counted as one.
            crossterm::queue!(
                self.writer,
                MoveToColumn(0),
                MoveUp(self.rows),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        for line in &lines {
            let text = ansi_line(&truncate(line, width), self.colors);
            // A carriage return as well, since the terminal may not add one to a line feed.
            write!(self.writer, "{text}\r\n")?;
        }
        crossterm::queue!(self.writer, EndSynchronizedUpdate)?;
        self.writer.flush()?;

        self.rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        Ok(())
    }
}

impl LiveBlock for RedrawnBlock {
    fn show(&mut self, content: &BlockContent) -> io::Result<()> {
        self.redraw(content, None)?;
        self.content = Some(content.clone());
        Ok(())
    }

    fn finish(&mut self, end: BlockEnd) -> io::Result<()> {
        match self.content.take() {
            Some(content) => self.redraw(&content, Some(end)),
            None => Ok(()),
        }
    }
}

/// A block written as plain lines, for stderr that is not a terminal.
struct PlainBlock {
    writer: Box<dyn Write>,
    title: String,

    /// The step or status of the last line written, `None` before the first.
    last: Option<Shown>,
}

/// What the last plain line said, which decides whether the next content earns a line.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Shown {
    /// The step label or status.
    label: String,

    /// The step index, `None` for a status.
    step: Option<usize>,

    /// The tenth of progress last written, from 0 to 10.
    tenth: Option<u8>,
}

impl PlainBlock {
    fn new(writer: Box<dyn Write>, title: &str) -> Self {
        Self {
            writer,
            title: title.to_owned(),
            last: None,
        }
    }
}

impl LiveBlock for PlainBlock {
    fn show(&mut self, content: &BlockContent) -> io::Result<()> {
        let shown = match content {
            BlockContent::Steps {
                labels,
                current,
                progress,
            } => Shown {
                tenth: progress
                    .as_ref()
                    .and_then(|progress| progress.percent)
                    .map(|percent| percent.min(100) / 10),
                label: labels.get(*current).cloned().unwrap_or_default(),
                step: Some(*current),
            },
            BlockContent::Status(label) => Shown {
                label: label.clone(),
                step: None,
                tenth: None,
            },
        };

        let changed = match &self.last {
            None => {
                writeln!(self.writer, "{}", self.title)?;
                true
            }
            Some(last) if last.label != shown.label || last.step != shown.step => true,
            // Within one step, only another tenth of progress earns a line.
            Some(last) => shown.tenth > last.tenth,
        };
        if changed {
            writeln!(self.writer, "{}", content.line())?;
            self.writer.flush()?;
            self.last = Some(shown);
        }
        Ok(())
    }

    fn finish(&mut self, _end: BlockEnd) -> io::Result<()> {
        // Every change was already written; the owner prints the outcome.
        Ok(())
    }
}

/// How one row of a block is marked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RowState {
    Finished,
    Current,
    Failed,
    Pending,
}

/// The row marks, padded to one width so labels line up whatever the marks.
struct Marks {
    finished: String,
    current: String,
    failed: String,
    pending: String,
}

impl Marks {
    fn new(symbols: Symbols) -> Self {
        let marks = [symbols.success(), symbols.step(), symbols.error()];
        let width = marks.iter().map(|mark| text_width(mark)).max().unwrap_or(0);
        let pad = |mark: &str| format!("{mark}{}", " ".repeat(width - text_width(mark)));
        Self {
            finished: pad(marks[0]),
            current: pad(marks[1]),
            failed: pad(marks[2]),
            pending: " ".repeat(width),
        }
    }

    fn row(&self, state: RowState, label: &str) -> RenderedLine {
        let (mark, mark_role, label_role) = match state {
            RowState::Finished => (&self.finished, Role::Success, Role::Plain),
            RowState::Current => (&self.current, Role::Accent, Role::Heading),
            RowState::Failed => (&self.failed, Role::Error, Role::Heading),
            RowState::Pending => (&self.pending, Role::Plain, Role::Hint),
        };
        vec![
            piece(Role::Plain, "  "),
            piece(mark_role, mark),
            piece(label_role, label),
        ]
    }
}

fn piece(role: Role, text: &str) -> Piece {
    Piece {
        role,
        text: text.to_owned(),
    }
}

/// Cuts a line to `width` columns, dropping the pieces past it.
fn truncate(line: &RenderedLine, width: usize) -> RenderedLine {
    let mut left = width;
    let mut cut = Vec::new();
    for piece in line {
        let mut text = String::new();
        for character in piece.text.chars() {
            let columns = text_width(character.encode_utf8(&mut [0; 4]));
            if columns > left {
                left = 0;
                break;
            }
            left -= columns;
            text.push(character);
        }
        if !text.is_empty() {
            cut.push(Piece {
                role: piece.role,
                text,
            });
        }
        if left == 0 {
            break;
        }
    }
    cut
}

fn terminal_width() -> Option<u16> {
    crossterm::terminal::size().ok().map(|(columns, _)| columns)
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        io::{self, Write},
        num::NonZeroU16,
        rc::Rc,
    };

    use super::{
        BlockContent, BlockEnd, LiveBlock, PlainBlock, RedrawnBlock, StepProgress,
        plain_block_lines,
    };
    use crate::terminal::render::Symbols;

    const TITLE: &str = "Waiting for Qwen 3.8 27B on gpu1";

    #[test]
    fn plain_lines_follow_step_changes_and_tenths_of_progress() {
        let written = Shared::default();
        let mut block = PlainBlock::new(Box::new(written.clone()), TITLE);

        for content in starting_sequence() {
            block.show(&content).expect("show");
        }
        block.finish(BlockEnd::Done).expect("finish");

        assert_eq!(
            written.text().lines().collect::<Vec<_>>(),
            [
                TITLE,
                "Checking artifacts",
                "Downloading artifacts: 0 B / 7.2 GB downloaded · 0%",
                "Downloading artifacts: 3.1 GB / 7.2 GB downloaded · 43%",
                "Downloading artifacts: 7.2 GB / 7.2 GB downloaded · 100%",
                "Loading model: 7.2 GB / 7.2 GB verified · 100%",
                "Ready",
            ]
        );
    }

    #[test]
    fn plain_lines_skip_progress_within_the_same_tenth_and_without_a_percentage() {
        let written = Shared::default();
        let mut block = PlainBlock::new(Box::new(written.clone()), TITLE);

        for (text, percent) in [
            ("1.0 GB downloaded", None),
            ("2.0 GB downloaded", None),
            ("2.0 GB / 7.2 GB downloaded · 27%", Some(27)),
            ("2.1 GB / 7.2 GB downloaded · 29%", Some(29)),
            ("2.2 GB / 7.2 GB downloaded · 30%", Some(30)),
        ] {
            block.show(&downloading(text, percent)).expect("show");
        }
        block
            .show(&BlockContent::Status("Unavailable".to_owned()))
            .expect("status");
        block
            .show(&BlockContent::Status("Unavailable".to_owned()))
            .expect("same status");

        assert_eq!(
            written.text().lines().collect::<Vec<_>>(),
            [
                TITLE,
                "Downloading artifacts: 1.0 GB downloaded",
                "Downloading artifacts: 2.0 GB / 7.2 GB downloaded · 27%",
                "Downloading artifacts: 2.2 GB / 7.2 GB downloaded · 30%",
                "Unavailable",
            ]
        );
    }

    #[test]
    fn blocks_tick_finished_steps_and_mark_the_current_one_with_its_progress() {
        let snapshots = starting_sequence()
            .iter()
            .map(|content| plain_block_lines(TITLE, content, None))
            .collect::<Vec<_>>();

        assert_eq!(
            snapshots[0],
            [
                TITLE,
                "  › Checking artifacts",
                "    Downloading artifacts",
                "    Preparing engine",
                "    Starting",
                "    Loading model",
            ]
        );
        assert_eq!(
            snapshots[2][1..3],
            [
                "  ✔ Checking artifacts".to_owned(),
                "  › Downloading artifacts  3.1 GB / 7.2 GB downloaded · 43%  ██████████░░░░░░░░░░░░░░"
                    .to_owned(),
            ]
        );
        assert_eq!(
            snapshots[3][2],
            "  › Downloading artifacts  7.2 GB / 7.2 GB downloaded · 100%  ████████████████████████"
        );
        assert_eq!(
            snapshots[4][1..],
            [
                "  ✔ Checking artifacts",
                "  ✔ Downloading artifacts",
                "  ✔ Preparing engine",
                "  ✔ Starting",
                "  › Loading model  7.2 GB / 7.2 GB verified · 100%  ████████████████████████",
            ]
        );
        assert_eq!(snapshots[5], [TITLE, "  › Ready"]);
    }

    #[test]
    fn finishing_settles_the_rows_of_the_last_content() {
        let loading = &starting_sequence()[4];

        assert_eq!(
            plain_block_lines(TITLE, loading, Some(BlockEnd::Done))[1..],
            [
                "  ✔ Checking artifacts",
                "  ✔ Downloading artifacts",
                "  ✔ Preparing engine",
                "  ✔ Starting",
                "  ✔ Loading model",
            ]
        );
        assert_eq!(
            plain_block_lines(TITLE, loading, Some(BlockEnd::Failed))[5],
            "  ✘ Loading model  7.2 GB / 7.2 GB verified · 100%"
        );
        assert_eq!(
            plain_block_lines(TITLE, loading, Some(BlockEnd::Stopped)),
            plain_block_lines(TITLE, loading, None)
        );
        assert_eq!(
            plain_block_lines(
                TITLE,
                &BlockContent::Status("Queued".to_owned()),
                Some(BlockEnd::Failed)
            ),
            [TITLE, "  ✘ Queued"]
        );
    }

    #[test]
    fn ascii_marks_keep_labels_aligned() {
        let lines = super::block_lines(TITLE, &starting_sequence()[2], None, Symbols::ASCII)
            .iter()
            .map(crate::terminal::render::plain_text)
            .collect::<Vec<_>>();

        assert_eq!(
            lines[1..4],
            [
                "  OK Checking artifacts".to_owned(),
                "  >  Downloading artifacts  3.1 GB / 7.2 GB downloaded · 43%  ##########..............".to_owned(),
                "     Preparing engine".to_owned(),
            ]
        );
    }

    #[test]
    fn redrawn_block_replaces_itself_in_place_as_it_grows_and_shrinks() {
        let written = Shared::default();
        let mut block = RedrawnBlock::new(
            Box::new(written.clone()),
            TITLE,
            Symbols::UNICODE,
            false,
            || Some(50),
        );
        let mut screen = vt100::Parser::new(
            NonZeroU16::new(12).expect("rows"),
            NonZeroU16::new(50).expect("columns"),
            0,
        );
        screen.process(b"$ dotc model wait qwen\r\n");

        for content in starting_sequence() {
            block.show(&content).expect("show");
            screen.process(&written.take());
        }
        assert_eq!(
            screen_rows(&screen),
            ["$ dotc model wait qwen", TITLE, "  › Ready"]
        );

        block.show(&starting_sequence()[2]).expect("grow back");
        block.finish(BlockEnd::Failed).expect("finish");
        screen.process(&written.take());
        assert_eq!(
            screen_rows(&screen),
            [
                "$ dotc model wait qwen",
                TITLE,
                "  ✔ Checking artifacts",
                // Cut one column short of the 50-column terminal.
                "  ✘ Downloading artifacts  3.1 GB / 7.2 GB downlo",
                "    Preparing engine",
                "    Starting",
                "    Loading model",
            ]
        );
        assert_eq!(screen.screen().cursor_position(), (7, 0));
    }

    #[test]
    fn redrawn_block_settles_from_the_first_column_after_an_echoed_interrupt() {
        let written = Shared::default();
        let mut block = RedrawnBlock::new(
            Box::new(written.clone()),
            TITLE,
            Symbols::UNICODE,
            false,
            || Some(50),
        );
        let mut screen = vt100::Parser::new(
            NonZeroU16::new(12).expect("rows"),
            NonZeroU16::new(50).expect("columns"),
            0,
        );

        block
            .show(&BlockContent::Status("Queued".to_owned()))
            .expect("show");
        screen.process(&written.take());
        // The terminal echoes the interrupt where the cursor waits.
        screen.process(b"^C");
        block.finish(BlockEnd::Stopped).expect("finish");
        screen.process(&written.take());

        assert_eq!(screen_rows(&screen), [TITLE, "  › Queued"]);
        assert_eq!(screen.screen().cursor_position(), (2, 0));
    }

    #[test]
    fn redrawn_block_styles_rows_when_colors_are_on() {
        let written = Shared::default();
        let mut block = RedrawnBlock::new(
            Box::new(written.clone()),
            TITLE,
            Symbols::UNICODE,
            true,
            || Some(80),
        );

        block
            .show(&BlockContent::Status("Queued".to_owned()))
            .expect("show");

        let text = written.text();
        assert!(
            text.contains(&format!("\x1b[1m{TITLE}\x1b[0m\r\n")),
            "{text:?}"
        );
        assert!(
            text.contains("  \x1b[36m› \x1b[0m\x1b[1mQueued\x1b[0m\r\n"),
            "{text:?}"
        );
    }

    /// Checking, downloading at 0, 43 and 100 %, loading, then ready without steps.
    fn starting_sequence() -> Vec<BlockContent> {
        let steps = |current, progress: Option<(&str, u8)>| BlockContent::Steps {
            labels: [
                "Checking artifacts",
                "Downloading artifacts",
                "Preparing engine",
                "Starting",
                "Loading model",
            ]
            .map(str::to_owned)
            .to_vec(),
            current,
            progress: progress.map(|(text, percent)| StepProgress {
                text: text.to_owned(),
                percent: Some(percent),
            }),
        };
        vec![
            steps(0, None),
            steps(1, Some(("0 B / 7.2 GB downloaded · 0%", 0))),
            steps(1, Some(("3.1 GB / 7.2 GB downloaded · 43%", 43))),
            steps(1, Some(("7.2 GB / 7.2 GB downloaded · 100%", 100))),
            steps(4, Some(("7.2 GB / 7.2 GB verified · 100%", 100))),
            BlockContent::Status("Ready".to_owned()),
        ]
    }

    fn downloading(text: &str, percent: Option<u8>) -> BlockContent {
        BlockContent::Steps {
            labels: vec![
                "Checking artifacts".to_owned(),
                "Downloading artifacts".to_owned(),
            ],
            current: 1,
            progress: Some(StepProgress {
                text: text.to_owned(),
                percent,
            }),
        }
    }

    fn screen_rows(screen: &vt100::Parser) -> Vec<String> {
        let mut rows = screen
            .screen()
            .rows(0, 60)
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    /// A writer whose bytes a test reads back.
    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<Vec<u8>>>);

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.borrow().clone()).expect("UTF-8")
        }

        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut self.0.borrow_mut())
        }
    }

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
