//! The read-only task and agent board.

use std::io::{self, IsTerminal as _, Write as _};
use std::time::{Duration, Instant};

use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use swarm_store::{BoardSnapshot, Store};

use crate::agent::dollars;

const TASK_GROUPS: [&str; 6] = ["running", "reviewing", "held", "queued", "failed", "merged"];
const FINISHED_LIMIT: usize = 10;
const RECENT_EVENTS: usize = 10;
const PIPE_WIDTH: u16 = 120;

/// Render one board frame as plain text, limiting each line to `width` characters.
pub fn render(snapshot: &BoardSnapshot, width: u16) -> Vec<String> {
    let mut lines = vec!["Agents".into()];
    if snapshot.agents.is_empty() {
        lines.push("  No agents yet.".into());
    }
    for agent in &snapshot.agents {
        let role = if agent.is_orchestrator {
            " [orchestrator]"
        } else {
            ""
        };
        let usage = &agent.usage;
        let tokens = u128::from(usage.input_tokens) + u128::from(usage.output_tokens);
        let name = if agent.display_name == agent.id.as_str() {
            String::new()
        } else {
            format!(" ({})", agent.display_name)
        };
        lines.push(format!(
            "  {} {} busy {}/{}{} | {} tokens ({} cache read) | ${} (estimate){}",
            agent.id,
            agent.provider,
            agent.running,
            agent.concurrency_cap,
            role,
            tokens,
            usage.cache_read_tokens,
            dollars(usage.cost_usd_micros),
            name,
        ));
    }

    lines.extend([String::new(), "Tasks".into()]);
    if snapshot.tasks.is_empty() {
        lines.push("  No tasks yet.".into());
    }
    for state in TASK_GROUPS {
        let mut tasks: Vec<_> = snapshot
            .tasks
            .iter()
            .filter(|task| task.state == state)
            .collect();
        if tasks.is_empty() {
            continue;
        }
        if matches!(state, "failed" | "merged") {
            tasks.sort_unstable_by_key(|task| std::cmp::Reverse((task.updated_at, task.id)));
            tasks.truncate(FINISHED_LIMIT);
        }
        lines.push(format!("  {state}"));
        for task in tasks {
            let mut line = format!("    {}", task.id);
            if let Some(agent) = &task.agent_id {
                line.push_str(&format!(" @{agent}"));
            }
            if let Some(branch) = &task.branch {
                line.push_str(&format!(" [{branch}]"));
            }
            line.push_str(&format!("  {}", task.prompt));
            if let Some(reason) = &task.reason {
                line.push_str(&format!(" | {reason}"));
            }
            lines.push(line);
        }
    }

    lines.extend([String::new(), "Recent events".into()]);
    if snapshot.events.is_empty() {
        lines.push("  No events yet.".into());
    }
    for event in &snapshot.events {
        let mut line = format!("  {}", event.kind);
        if let Some(task) = event.task_id {
            line.push_str(&format!(" {task}"));
        }
        if let Some(agent) = &event.agent_id {
            line.push_str(&format!(" @{agent}"));
        }
        line.push_str(&format!("  {}", event.message));
        lines.push(line);
    }

    lines.into_iter().map(|line| clip(&line, width)).collect()
}

fn clip(line: &str, width: u16) -> String {
    line.chars()
        .take(usize::from(width))
        .map(|c| {
            // Task prompts, reasons and event messages may contain terminal control sequences.
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Print one frame, or refresh the board until the user leaves the alternate screen.
pub fn run(
    store: &Store,
    interval: Duration,
    once: bool,
    out: &mut io::Stdout,
) -> anyhow::Result<()> {
    if once {
        let width = if out.is_terminal() {
            terminal::size()?.0
        } else {
            PIPE_WIDTH
        };
        for line in render(&store.board_snapshot(RECENT_EVENTS)?, width) {
            writeln!(out, "{line}")?;
        }
        out.flush()?;
        return Ok(());
    }

    anyhow::ensure!(
        io::stdin().is_terminal() && out.is_terminal(),
        "watch requires a terminal; use --once for plain output"
    );
    let mut screen = WatchScreen::enter(out)?;
    let mut offset = 0usize;
    loop {
        let started = Instant::now();
        let (width, height) = terminal::size()?;
        let lines = render(&store.board_snapshot(RECENT_EVENTS)?, width);
        let visible = usize::from(height.saturating_sub(1));
        let max_offset = lines.len().saturating_sub(visible);
        offset = offset.min(max_offset);
        screen.draw(&lines, offset, visible, width)?;

        while event::poll(interval.saturating_sub(started.elapsed()))? {
            match event::read()? {
                Event::Resize(..) => break,
                // Windows reports key releases as separate events.
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if exits(key) {
                        return Ok(());
                    }
                    let next = match key.code {
                        KeyCode::Up => offset.saturating_sub(1),
                        KeyCode::Down => offset.saturating_add(1).min(max_offset),
                        _ => offset,
                    };
                    if next != offset {
                        offset = next;
                        screen.draw(&lines, offset, visible, width)?;
                    }
                }
                _ => {}
            }
            if started.elapsed() >= interval {
                break;
            }
        }
    }
}

fn exits(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
        || (matches!(key.code, KeyCode::Char('c' | 'C'))
            && key.modifiers.contains(KeyModifiers::CONTROL))
}

/// Restore raw mode and the alternate screen on every exit path.
struct WatchScreen<'a>(&'a mut io::Stdout);

impl<'a> WatchScreen<'a> {
    fn enter(out: &'a mut io::Stdout) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self(out);
        execute!(screen.0, EnterAlternateScreen)?;
        Ok(screen)
    }

    fn draw(
        &mut self,
        lines: &[String],
        offset: usize,
        visible: usize,
        width: u16,
    ) -> io::Result<()> {
        queue!(self.0, Clear(ClearType::All))?;
        for (row, line) in (0..).zip(lines.iter().skip(offset).take(visible)) {
            queue!(
                self.0,
                MoveTo(0, row),
                Clear(ClearType::CurrentLine),
                Print(line)
            )?;
        }
        if visible > 0 {
            let footer = clip("Up/Down scroll | q / Esc / Ctrl+C quit", width);
            let row = u16::try_from(visible).unwrap_or(u16::MAX);
            queue!(
                self.0,
                MoveTo(0, row),
                Clear(ClearType::CurrentLine),
                Print(footer)
            )?;
        }
        self.0.flush()
    }
}

impl Drop for WatchScreen<'_> {
    fn drop(&mut self) {
        let _ = execute!(self.0, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use swarm_core::{TaskId, Timestamp};
    use swarm_store::BoardTask;

    use super::*;

    fn task(id: u64, state: &str, prompt: &str) -> BoardTask {
        BoardTask {
            id: TaskId(id),
            state: state.into(),
            reason: None,
            prompt: prompt.into(),
            agent_id: None,
            branch: None,
            updated_at: Timestamp(id),
        }
    }

    #[test]
    fn groups_tasks_in_board_order() {
        let snapshot = BoardSnapshot {
            tasks: TASK_GROUPS
                .iter()
                .rev()
                .zip(1..)
                .map(|(state, id)| task(id, state, state))
                .collect(),
            ..BoardSnapshot::default()
        };
        let lines = render(&snapshot, 80);
        let sections: Vec<_> = lines
            .iter()
            .filter_map(|line| line.strip_prefix("  "))
            .filter(|line| TASK_GROUPS.contains(line))
            .collect();
        assert_eq!(sections, TASK_GROUPS);
    }

    #[test]
    fn displays_only_the_ten_most_recent_tasks_per_finished_state() {
        let snapshot = BoardSnapshot {
            tasks: ["merged", "failed"]
                .into_iter()
                .flat_map(|state| {
                    (1..=12).map(move |id| {
                        let mut task = task(id, state, &format!("{state}-entry-{id:02}"));
                        task.updated_at = Timestamp(13 - id);
                        task
                    })
                })
                .collect(),
            ..BoardSnapshot::default()
        };
        let lines = render(&snapshot, 80);
        for state in ["merged", "failed"] {
            let prefix = format!("{state}-entry-");
            let shown: Vec<_> = lines
                .iter()
                .filter_map(|line| line.split_once(&prefix).map(|(_, suffix)| suffix))
                .collect();
            assert_eq!(
                shown,
                ["01", "02", "03", "04", "05", "06", "07", "08", "09", "10"]
            );
        }
    }

    #[test]
    fn clips_by_character_and_neutralizes_terminal_controls() {
        let snapshot = BoardSnapshot {
            tasks: vec![task(1, "queued", "é界🙂xyz\x1b\n")],
            ..BoardSnapshot::default()
        };
        assert!(render(&snapshot, 0).iter().all(String::is_empty));
        assert!(
            render(&snapshot, 5)
                .iter()
                .all(|line| line.chars().count() <= 5)
        );
        assert!(render(&snapshot, 11).contains(&"    t1  é界🙂".to_string()));
        assert!(render(&snapshot, 80).contains(&"    t1  é界🙂xyz  ".to_string()));
    }

    #[test]
    fn describes_empty_board() {
        let lines = render(&BoardSnapshot::default(), 80);
        assert_eq!(
            lines,
            [
                "Agents",
                "  No agents yet.",
                "",
                "Tasks",
                "  No tasks yet.",
                "",
                "Recent events",
                "  No events yet."
            ]
        );
    }
}
