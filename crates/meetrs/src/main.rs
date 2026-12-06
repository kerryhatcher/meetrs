//! meetrs binary: terminal meeting recorder CLI and TUI.

mod cli;
mod ui;

fn main() -> anyhow::Result<()> {
    cli::run()
}
