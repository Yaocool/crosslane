//! Static shell-completion generation.

use clap::{CommandFactory, ValueEnum};
use clap_complete::{generate, shells};
use std::io::Write;

use crate::{cli::guide::Topic, CompletionShell};

pub fn print(shell: CompletionShell) -> std::io::Result<()> {
    // Static generators suggest hidden globals too. Give the pool query
    // options to the read actions explicitly in the completion tree only.
    let root = crate::Cli::command().mut_subcommand("pool", |pool| {
        let query = pool
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .cloned()
            .map(|arg| arg.global(false))
            .collect::<Vec<_>>();
        pool.mut_args(|arg| arg.global(false))
            .mut_subcommand("list", |list| list.args(query.clone()))
            .mut_subcommand("scheduling", |group| {
                group.mut_subcommand("status", |status| status.args(query))
            })
    });
    let mut command = super::decorate(root);
    let binary_name = command.get_name().to_owned();
    let mut output = std::io::stdout();
    match shell {
        CompletionShell::Bash => generate(shells::Bash, &mut command, binary_name, &mut output),
        CompletionShell::Zsh => generate(shells::Zsh, &mut command, binary_name, &mut output),
        CompletionShell::Fish => {
            generate(shells::Fish, &mut command, binary_name, &mut output);
            let topics = Topic::value_variants()
                .iter()
                .map(|topic| topic.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            writeln!(
                output,
                "complete -c crosslane -n \"__fish_crosslane_using_subcommand guide\" -f -a \"{topics}\""
            )?;
        }
    }
    Ok(())
}
