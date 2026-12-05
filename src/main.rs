//! meetrs binary: a thin wrapper around [`meetrs::cli::run`].

fn main() -> anyhow::Result<()> {
    meetrs::cli::run()
}
