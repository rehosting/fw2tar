use std::process::exit;

use clap::Parser;

use fw2tar::args::Args;
use fw2tar::BestExtractor;

fn main() {
    let args = Args::parse();

    if args.loud {
        let current_env = std::env::var("FW2TAR_LOG").unwrap_or_default();
        if !current_env.contains("trace") {
            std::env::set_var("FW2TAR_LOG", "debug");
        }
    }

    pretty_env_logger::init_custom_env("FW2TAR_LOG");

    if args.firmware.is_dir() {
        if let Err(e) = fw2tar::build_from_list(args) {
            eprintln!("{e}");
            exit(1);
        }
        return;
    }

    match fw2tar::main(args) {
        Ok((res, output_path, timed_out)) => {
            match res {
                BestExtractor::Best(extractor) => {
                    println!("Best extractor: {extractor}, archive at {output_path:?}");
                }
                BestExtractor::Only(extractor) => {
                    println!("Only extractor: {extractor}, archive at {output_path:?}");
                }
                BestExtractor::None => {
                    println!("No extractor succeeded.");
                    exit(2);
                }
            }

            if timed_out {
                eprintln!(
                    "The archive is incomplete: no extractor finished in time. Use a higher --timeout."
                );
                exit(3);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            exit(1);
        }
    }
}
