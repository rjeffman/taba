//! Thin CLI wrapper over the `reviewer` library.

mod cli;

use crate::cli::CliError;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse_args(&argv) {
        Ok(args) => args,
        Err(CliError::InvalidInput(msg)) => {
            eprintln!("{msg}");
            cli::print_usage();
            std::process::exit(cli::EXIT_INVALID_INPUT);
        }
        Err(CliError::Runtime(msg)) => {
            eprintln!("{msg}");
            std::process::exit(cli::EXIT_RUNTIME_FAILURE);
        }
    };
    std::process::exit(cli::run(&args));
}
