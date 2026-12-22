mod boot;
mod btrfs;
mod cli;
mod commands;
mod config;
mod doctor;
mod group;
mod lock;
mod orphan;
mod pacman;
mod pacman_db;
mod pacman_hooks;
mod pacman_log;
mod proc;
mod rename;
mod rollback;
mod snapper;
mod space;
mod sudo;
mod ui;

use anyhow::Result;
use clap::Parser;

fn main() -> Result<()> {
    let cli = cli::Cli::parse();
    sudo::ensure_root()?;
    // Tudo daqui em diante roda como root e chama btrfs/snapper/mount/mkinitcpio
    // pelo nome. PATH fixo: um sudo que preserve o PATH do usuário não deve
    // decidir qual binário o root executa. Único thread neste ponto.
    unsafe { std::env::set_var("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin") };
    btrfs::unmount_on_termination();
    let result = dispatch(cli.command);
    // O erro sai antes do sinal: entregue primeiro, o Ctrl-C guardado mataria
    // o processo sem dizer por que o comando falhou. O reboot barrado já disse
    // o motivo na tela; falta só o status de saída.
    if let Err(e) = &result
        && !e.is::<commands::RebootBlocked>()
    {
        eprintln!("Error: {e:?}");
    }
    // Ponto seguro de último caso: um Ctrl-C guardado numa janela crítica que
    // nenhum ponto anterior entregou vale aqui, com o comando já terminado.
    proc::deliver_deferred_signal();
    if result.is_err() {
        std::process::exit(1);
    }
    Ok(())
}

fn dispatch(command: cli::Command) -> Result<()> {
    match command {
        // Comandos mutantes usam lock global. List é read-only; boot-clean
        // pula limpo se houver contenção e tenta de novo no próximo boot.
        cli::Command::Save { description: _, pacman: true } => {
            let cmdline = commands::prepare_hook_output();
            let saved =
                lock::acquire_waiting(std::time::Duration::from_secs(10)).and_then(|_lock| commands::save_pacman(cmdline));
            hook_exit(saved)
        }
        cli::Command::Save { description, pacman: false } => {
            let _lock = lock::acquire()?;
            commands::save(description)
        }
        cli::Command::Restore => {
            let _lock = lock::acquire()?;
            commands::restore()
        }
        cli::Command::Delete { yes, purge } => {
            let _lock = lock::acquire()?;
            commands::delete(yes, purge)
        }
        cli::Command::Trash => {
            let _lock = lock::acquire()?;
            commands::trash()
        }
        cli::Command::Rename { id, description } => {
            let _lock = lock::acquire()?;
            rename::run(id, description)
        }
        cli::Command::List => commands::list(),
        cli::Command::Log => commands::log(),
        // O lock vale em cada gravação, não na tela inteira (ver ui::setup::change).
        cli::Command::Setup => ui::setup::run(),
        cli::Command::Pacman { action: None } => commands::pacman_status(),
        cli::Command::Pacman { action: Some(action) } => {
            let _lock = lock::acquire()?;
            commands::pacman_switch(matches!(action, cli::PacmanAction::On))
        }
        cli::Command::Doctor { root, boot, apply } => doctor::run(root, boot, apply),
        // Com AbortOnFail: o código de saída 1 do hook_exit aborta a transação.
        cli::Command::PendingCheck => {
            commands::prepare_hook_output();
            hook_exit(commands::pending_check())
        }
        // Só lê: sem o lock do snapg, uma tela do snapg aberta não atrasa o pacman.
        cli::Command::BootCheck => {
            commands::prepare_hook_output();
            hook_exit(commands::boot_check())
        }
        // Só lê até o Enter; o lock é pego antes de abrir a lista de apagar.
        cli::Command::Space => commands::space(),
        cli::Command::SpaceProbe => commands::space_probe(),
        cli::Command::BootClean => match lock::try_acquire()? {
            Some(_lock) => commands::boot_clean(),
            None => {
                ui::boot_clean::print_cleanup_deferred();
                Ok(())
            }
        },
    }
}

/// O erro de um hook do pacman sai no formato das outras linhas dele, não no
/// `Error:` do anyhow; o código de saída continua dizendo que falhou.
fn hook_exit(result: Result<()>) -> Result<()> {
    if let Err(error) = &result {
        ui::pacman::print_hook_failed(error);
        std::process::exit(1);
    }
    Ok(())
}
