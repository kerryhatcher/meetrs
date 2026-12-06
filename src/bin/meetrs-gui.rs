//! meetrs-gui binary: a thin wrapper around [`meetrs::gui::run`].

fn main() -> anyhow::Result<()> {
    meetrs::gui::run()
}
