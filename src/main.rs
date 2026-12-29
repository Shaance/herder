mod claude;
mod cli;
mod context;
mod dispatch;
mod dispatch_request;
mod doctor;
mod domain;
mod failure;
mod gc;
mod guard;
mod handlers;
mod handoff;
mod isolation;
mod output;
mod process;
mod program_resume;
mod progress;
mod render;
mod runs;
mod scripts;
mod store;
mod tail;
mod text;
mod usage;
mod verify;
mod wait;
mod work;
mod worktree;
mod writer_slot;

use clap::Parser;

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let json = args.iter().take_while(|a| *a != "--").any(|a| a == "--json");
    let cli = match cli::Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            if e.exit_code() == 0 {
                let _ = e.print();
                std::process::exit(0);
            }
            render::emit(json, Err(anyhow::anyhow!(e.to_string())), 2);
        }
    };
    render::emit(cli.json, handlers::handle(cli.command, cli.json), 1);
}
