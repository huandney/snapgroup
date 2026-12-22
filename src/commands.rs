use crate::boot;
use crate::btrfs;
use crate::config;
use crate::doctor;
use crate::group::{self, Group, Member};
use crate::lock;
use crate::orphan::{self, OrphanBackup};
use crate::pacman;
use crate::pacman_hooks;
use crate::pacman_log;
use crate::rollback::{self, RollbackError};
use crate::snapper;
use crate::space;
use crate::ui::restore::{
    Fat32BootAction, PendingAction, PendingPromptInfo, PendingSyncAction, PostRestoreAction,
    RegretEntry, RegretInfo, RestorePlan, select_restore_plan,
};
use crate::ui::delete::{self as delete_ui, DeleteContext, DeletePlan, Estimate};
use crate::ui::snapshots;
use crate::ui::space::{self as space_ui, Item, Kind, Slice};
use crate::ui::term::{clear_screen, confirm, header};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
enum RestoreRegretPolicy {
    Update,
    PreserveExisting,
}

impl RestoreRegretPolicy {
    fn needs_rescue_root_scan(self) -> bool {
        matches!(self, RestoreRegretPolicy::PreserveExisting)
    }
}

pub fn save(description: Option<String>) -> Result<()> {
    let cfg = config::load();
    let now = epoch_now()?;

    let configs = snapper::list_configs()?;
    if configs.is_empty() {
        bail!(
            "nenhuma config snapper encontrada. crie ao menos uma:\n  \
             sudo snapper -c root create-config /\n  \
             sudo snapper -c home create-config /home"
        );
    }

    // Gate: não criar checkpoints com uma restauração pendente de reboot —
    // resolve antes (concluir ou cancelar). Sem isto, o save prossegue num
    // estado transitório (root vivo = `_snapg_regret`, `.snapshots` já movido
    // pro destino) e só não destrói o Regret por acidente de derivação de nome.
    if gate_pending_restore_if_any(&configs)? {
        return Ok(());
    }

    let mut mountpoints = Vec::new();
    for cfg in &configs {
        mountpoints.push(snapper::config_subvolume(cfg)?);
    }

    // Sem nome: wizard interativo (membros + kernel como informação, campo de
    // nome com o auto-nome como placeholder — Enter direto o aceita). Sem TTY
    // (script/cron), usa o mesmo auto-nome sem prompt — interatividade
    // quebraria automações que nunca a pediram.
    let auto_name = default_checkpoint_name(now);
    let desc = match description {
        Some(d) => d,
        None if crate::ui::term::stdout_is_tty() => {
            let kernel = boot::kernel_label(Path::new("/"));
            let Some(d) = snapshots::prompt_save_name(
                &mut mountpoints,
                &kernel,
                &auto_name,
                cfg.keep_groups,
            )?
            else {
                snapshots::print_save_cancelled();
                // Cancelar o nome não cancela a manutenção da lixeira.
                let free_before = free_bytes(Path::new("/"));
                if purge_expired_trash(&cfg) > 0 {
                    report_freed(free_before, None, false);
                }
                return Ok(());
            };
            d
        }
        None => auto_name.clone(),
    };
    // Aceitar o nome padrão (Enter, ou sem TTY) marca o checkpoint como
    // automático: ele entra na retenção. Um nome escolhido o fixa.
    let auto = desc == auto_name;

    // Preflight: aborta antes de tocar estado se alguma config vive em outro FS.
    rollback::ensure_single_filesystem(&configs)?;

    // Só agora, depois do gate de pending: a varredura de ids chama o snapper,
    // que falha com uma restauração pendente (o `.snapshots` já foi movido).
    let id = unique_group_id()?;

    create_members(&configs, |cfg| snapper::create(cfg, &desc, id, auto, None))?;

    snapshots::print_save_created(id, &desc, &mut mountpoints);

    // Highlander: save mata regret existente — só depois do checkpoint estar
    // no disco. Na ordem inversa, uma falha do snapper levava o Regret embora
    // sem deixar nada no lugar.
    // btrfs subvolume delete é quase instantâneo (marca pra GC assíncrono do kernel).
    // O livre é lido antes: o Regret e o purge saem no mesmo "▪ Espaço".
    let free_before = free_bytes(Path::new("/"));
    let regrets = kill_regrets(&configs).context("checkpoint criado, mas o Regret anterior não foi removido")?;

    // Purga de carona: apaga de vez grupos cuja carência na lixeira venceu.
    // Depois do save e do Regret, para cair na mesma seção de Retenção do
    // cleanup (a nota do Regret fica sob Salvo).
    let purged = purge_expired_trash(&cfg);

    // Cleanup group-aware: o grupo recém-criado é o mais novo, logo protegido
    // pelo "manter os N mais novos". Best-effort — o snapshot já está no disco.
    // Só move para a lixeira: não libera espaço.
    run_cleanup(&cfg);
    if regrets + purged > 0 {
        report_freed(free_before, None, false);
    }
    Ok(())
}

/// Hooks do pacman: as linhas saem na margem, sob a do hook, e, como o pacman
/// lê a saída por um pipe, as cores seguem as dele. Devolve a linha de
/// comando do pacman, se ele for o pai.
pub fn prepare_hook_output() -> Option<Vec<String>> {
    crate::ui::term::set_hook_output();
    let cmdline = pacman::parent_cmdline();
    if cmdline.as_deref().is_some_and(pacman::pacman_shows_color) {
        console::set_colors_enabled(true);
        console::set_colors_enabled_stderr(true);
    }
    cmdline
}

/// Checkpoint do hook do pacman (PreTransaction). Sem prompt, sem a espera do
/// relatório de espaço e sem descartar o Regret: só o save manual é Highlander.
/// Um erro aqui não aborta a transação (o hook não usa `AbortOnFail`).
pub fn save_pacman(cmdline: Option<Vec<String>>) -> Result<()> {
    let cfg = config::load();
    let configs = snapper::list_configs()?;
    if configs.is_empty() {
        bail!("nenhuma config snapper encontrada: checkpoint do pacman não criado");
    }

    // O hook do snap-pac ativo também (link apagado à mão, ou renomeado numa
    // atualização dele): o snapg recua em vez de dobrar os snapshots.
    if pacman_hooks::status(&pacman_hooks::Dirs::system_default()).snap_pac_runs() {
        crate::ui::pacman::print_snap_pac_active();
        return Ok(());
    }

    // Com uma restauração pendente o snapper nem lista (o `.snapshots` já foi
    // movido). O kernel/initramfs já são barrados pelo pending-check; o resto
    // da transação segue sem checkpoint.
    if pending_restore_from_live(&configs)?.is_some() {
        snapshots::print_pacman_skipped_pending();
        return Ok(());
    }

    // Uma execução do paru/makepkg faz várias transações: a primeira cria o
    // checkpoint, as outras só contam nele. Restaurar desfaz a execução toda.
    let helper = cmdline.as_ref().and_then(|_| pacman::helper_above_parent());
    if let Some(helper) = &helper
        && let Some(covering) = covering_checkpoint(&helper.session)?
    {
        count_session_transaction(&covering);
        crate::ui::pacman::print_hook_covered(&covering);
        return Ok(());
    }

    let mut mountpoints = Vec::new();
    for cfg in &configs {
        mountpoints.push(snapper::config_subvolume(cfg)?);
    }
    // Os pacotes vêm no stdin só quando o pacman chamou: rodado à mão (script,
    // ssh sem tty) um stdin que nunca fecha travaria aqui com o lock pego.
    let targets = if cmdline.is_some() { pacman::read_targets() } else { Vec::new() };
    let desc = pacman::checkpoint_name(cmdline.as_deref(), &targets, helper.as_ref());
    let marks = snapper::PacmanMarks {
        anchor: pacman_log::anchor_now(),
        op: cmdline.as_deref().and_then(pacman::operation),
        session: helper.as_ref().map(|h| h.session.as_str()),
    };

    rollback::ensure_single_filesystem(&configs)?;
    let id = unique_group_id()?;
    create_members(&configs, |cfg| snapper::create(cfg, &desc, id, true, Some(&marks)))?;
    crate::ui::pacman::print_hook_saved(id, &desc, &mut mountpoints);

    purge_expired_trash(&cfg);
    run_cleanup(&cfg);
    Ok(())
}

/// O checkpoint do pacman mais novo, se ele for desta execução do ajudante.
/// O pacman não roda duas transações ao mesmo tempo, então o mais novo basta.
fn covering_checkpoint(session: &str) -> Result<Option<Group>> {
    let newest = group::list_groups()?.into_iter().find(group::is_pacman);
    Ok(newest.filter(|g| group::pacman_session(g) == Some(session)))
}

/// Best-effort: um membro que falha só deixa o `snapg log` mostrando menos
/// transações da execução.
fn count_session_transaction(group: &Group) {
    let count = group::pacman_transactions(group) + 1;
    for m in &group.members {
        let _ = snapper::set_session_transactions(&m.config, m.snapshot.number, group.id, count);
    }
}

/// `snapg pacman`: só leitura.
pub fn pacman_status() -> Result<()> {
    crate::ui::pacman::print_hook_status(&pacman_hooks::status(&pacman_hooks::Dirs::system_default()));
    Ok(())
}

/// `snapg pacman on|off`.
pub fn pacman_switch(on: bool) -> Result<()> {
    let status = switch_pacman_hooks(on)?;
    crate::ui::pacman::print_hook_switched(on, &status);
    Ok(())
}

/// Liga (`on`: snapg) ou desliga (snap-pac) os hooks e grava a escolha. É o
/// `snapg pacman on/off` e o item do `snapg setup`; devolve o estado depois.
pub fn switch_pacman_hooks(on: bool) -> Result<pacman_hooks::Status> {
    let dirs = pacman_hooks::Dirs::system_default();
    let before = pacman_hooks::status(&dirs);
    if on {
        pacman_hooks::enable(&dirs, &before)?;
    } else {
        pacman_hooks::disable(&dirs, &before)?;
    }
    pacman_hooks::record_choice(on)?;
    Ok(pacman_hooks::status(&dirs))
}

/// `snapg log`: só leitura, como o `list`.
pub fn log() -> Result<()> {
    let groups: Vec<Group> = group::list_groups()?.into_iter().filter(group::is_pacman).collect();
    if groups.is_empty() {
        crate::ui::pacman::print_no_pacman_groups();
        return Ok(());
    }
    crate::ui::pacman::browse(&groups)
}

/// Cria um membro por config. Um membro que falha desfaz os já criados: grupo
/// pela metade apareceria no restore como checkpoint e restauraria só parte do
/// sistema.
fn create_members(configs: &[String], create: impl Fn(&str) -> Result<u32>) -> Result<()> {
    let mut created: Vec<(&String, u32)> = Vec::new();
    for cfg in configs {
        match create(cfg) {
            Ok(number) => created.push((cfg, number)),
            Err(e) => {
                for (done_cfg, number) in created {
                    let _ = snapper::delete(done_cfg, number);
                }
                return Err(e).with_context(|| format!("criar snapshot em '{cfg}'"));
            }
        }
    }
    Ok(())
}

/// Razão da ida pra lixeira, gravada no userdata pra futura tela `snapg trash`
/// distinguir poda automática de exclusão manual (janelas de carência podem
/// divergir depois).
#[derive(Clone, Copy)]
enum TrashReason {
    Cleanup,
    Manual,
}

impl TrashReason {
    fn as_str(self) -> &'static str {
        match self {
            TrashReason::Cleanup => "cleanup",
            TrashReason::Manual => "manual",
        }
    }
}

/// Marca todos os membros do grupo como lixeira. Best-effort por membro: um
/// membro que falha não impede os outros — o grupo fica meio-marcado, mas
/// `is_trashed` (qualquer membro) já o esconde e o próximo purge completa.
fn trash_group(g: &Group, trash_epoch: i64, reason: TrashReason) -> usize {
    let mut ok = 0;
    for m in &g.members {
        match snapper::trash(&m.config, m.snapshot.number, g.id, trash_epoch, reason.as_str()) {
            Ok(()) => ok += 1,
            Err(e) => snapshots::print_trash_member_failed(&m.config, m.snapshot.number, &e),
        }
    }
    ok
}

fn run_cleanup(cfg: &config::Config) {
    if cfg.keep_groups == 0 && cfg.keep_pacman == 0 {
        return; // ilimitado
    }
    if sees_half_checkpoints() {
        return;
    }
    if let Err(e) = try_cleanup(cfg) {
        snapshots::print_cleanup_failed(&e);
    }
}

fn try_cleanup(cfg: &config::Config) -> Result<()> {
    let groups = group::list_groups()?; // visíveis, newest-first
    // Só automáticos contam e saem; fixos ficam até um `delete`. Os do save e
    // os do pacman são filas separadas.
    let mut prune = group::groups_to_prune(&groups, cfg.keep_groups);
    prune.extend(group::pacman_groups_to_prune(&groups, cfg.keep_pacman));
    if prune.is_empty() {
        return Ok(());
    }
    let trash_epoch = epoch_now()?;
    let mut moved = 0;
    for g in prune {
        if trash_group(g, trash_epoch, TrashReason::Cleanup) > 0 {
            moved += 1;
        }
    }
    if moved > 0 {
        snapshots::print_cleanup_done(moved);
    }
    Ok(())
}

/// Snapshots que o purge apagou de vez (vencidos e Regrets duplicados), para
/// o chamador saber se há espaço a medir. Conta também os de um grupo que
/// falhou no meio: eles já saíram.
fn purge_expired_trash(cfg: &config::Config) -> usize {
    let (deleted, result) = try_purge_expired_trash(cfg);
    if let Err(e) = result {
        snapshots::print_purge_failed(&e);
    }
    deleted
}

fn try_purge_expired_trash(cfg: &config::Config) -> (usize, Result<()>) {
    if sees_half_checkpoints() {
        return (0, Ok(()));
    }
    let trashed = match group::list_trashed_groups() {
        Ok(trashed) => trashed,
        Err(e) => return (0, Err(e)),
    };
    if trashed.is_empty() {
        return (0, Ok(()));
    }
    let mut deleted = purge_duplicate_regrets_in_groups(&trashed);

    // O parser limita trash_prune_days a MAX_PRUNE_DAYS, então o cast e a
    // multiplicação não estouram i64.
    let listed = group::list_trashed_groups()
        .and_then(|trashed| Ok((trashed, epoch_now()? - cfg.trash_prune_days as i64 * 86_400)));
    let (trashed, cutoff) = match listed {
        Ok(listed) => listed,
        Err(e) => return (deleted, Err(e)),
    };
    let mut purged = 0;
    for g in &trashed {
        let Some(marked_at) = group::trash_epoch(g) else {
            continue;
        };
        if marked_at > cutoff {
            continue; // ainda na carência
        }
        let (n, result) = delete_group_members(g);
        deleted += n;
        match result {
            Ok(()) => purged += 1,
            Err(e) => snapshots::print_purge_member_failed(g.id, &e),
        }
    }
    if purged > 0 {
        snapshots::print_purge_done(purged);
    }
    (deleted, Ok(()))
}

/// Monta toplevel, varre regrets existentes e deleta. Idempotente.
fn kill_regrets(configs: &[String]) -> Result<usize> {
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;

    let result = rollback::delete_existing_regrets(&mount_path, configs);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

pub fn restore() -> Result<()> {
    restore_with_policy(RestoreRegretPolicy::Update)
}

pub fn restore_preserving_regret() -> Result<()> {
    restore_with_policy(RestoreRegretPolicy::PreserveExisting)
}

fn restore_with_policy(regret_policy: RestoreRegretPolicy) -> Result<()> {
    let configs = snapper::list_configs()?;
    if configs.is_empty() {
        bail!("nenhuma config snapper encontrada");
    }

    // Gate: uma restauração pendente de reboot não convive com um novo restore.
    // Resolve antes — concluir (reboot) ou cancelar — em vez de empilhar.
    if gate_pending_restore_if_any(&configs)? {
        return Ok(());
    }

    // Preflight: aborta antes de montar/deletar se alguma config vive em outro FS.
    rollback::ensure_single_filesystem(&configs)?;

    let mut groups = group::list_groups()?;

    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;

    let result = (|| -> Result<()> {
        if regret_policy.needs_rescue_root_scan() {
            groups = scan_groups_from_toplevel(&mount_path, &configs)?;
        }
        restore_inner(&groups, &configs, &mount_path, regret_policy)
    })();
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

/// Restaura só o `/` para um snapshot escolhido, preservando `home`/`root_home`.
/// O doctor usa isto para "manter o kernel do `/boot`" ajustando a outra ponta
/// (o `/`). Varre os snapshots de root direto do toplevel (funciona inclusive
/// num boot de resgate) e reverte com o subvol-alvo `@` explícito.
pub fn restore_root_only() -> Result<()> {
    let root_subvol = boot::default_root_subvol()
        .context("não foi possível determinar o subvol de / pelo fstab")?;

    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;

    let result = restore_root_only_inner(&mount_path, &root_subvol);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

fn pending_restore_from_live(configs: &[String]) -> Result<Option<Vec<rollback::Done>>> {
    let mut done = Vec::new();

    for cfg in configs {
        let mountpoint = snapper::config_subvolume(cfg)?;
        let live_subvol = btrfs::subvol_relative_path(Path::new(&mountpoint))
            .with_context(|| format!("descobrir subvol ativo de '{cfg}'"))?;
        let Some(current_subvol) = pending_current_subvol(&live_subvol) else {
            continue;
        };

        done.push(rollback::Done {
            config: cfg.clone(),
            mountpoint,
            current_subvol,
            backup_subvol: live_subvol,
        });
    }

    if done.is_empty() {
        return Ok(None);
    }
    Ok(Some(done))
}

pub(crate) fn gate_pending_restore_if_any(configs: &[String]) -> Result<bool> {
    let Some(done) = pending_restore_from_live(configs)? else {
        return Ok(false);
    };
    gate_pending_restore(done)?;
    Ok(true)
}

fn pending_current_subvol(live_subvol: &str) -> Option<String> {
    if let Some(current) = live_subvol.strip_suffix("_snapg_regret") {
        return (!current.is_empty()).then(|| current.to_string());
    }

    if let Some((current, label)) = live_subvol.split_once("_snapg_undo_")
        && !current.is_empty()
        && !label.is_empty()
    {
        return Some(current.to_string());
    }

    let (current, label) = live_subvol.split_once("_snapg_discard_")?;
    (!current.is_empty() && !label.is_empty()).then(|| current.to_string())
}

/// Há uma restauração aplicada mas ainda não reiniciada? Leitura pura, sem lock.
pub fn has_pending_restore() -> Result<bool> {
    let configs = snapper::list_configs()?;
    Ok(pending_restore_from_live(&configs)?.is_some())
}

/// Ponto de entrada do doctor para um pending: sincronizar o /boot com o destino
/// e reiniciar, ou cancelar. O lock global DEVE estar pego pelo caller.
pub fn doctor_resolve_pending() -> Result<()> {
    let configs = snapper::list_configs()?;
    let Some(done) = pending_restore_from_live(&configs)? else {
        return Ok(());
    };
    if pending_boot_synced(&done)? {
        resolve_pending_clean(&done)
    } else {
        resolve_pending_sync(&done)
    }
}

/// Gate de `restore`/`delete` (sob o lock do caller) quando há uma restauração
/// aplicada mas ainda não reiniciada. Sem checkpoints a oferecer:
/// - /boot casa com o destino → reiniciar é seguro: reiniciar / cancelar;
/// - /boot FAT32 ou não comprovadamente seguro → sincronizar antes do reboot.
fn gate_pending_restore(done: Vec<rollback::Done>) -> Result<()> {
    if pending_boot_synced(&done)? {
        resolve_pending_clean(&done)
    } else if crate::ui::restore::confirm_run_doctor()? {
        resolve_pending_sync(&done)
    } else {
        Ok(())
    }
}

/// /boot casa com o destino: reiniciar é seguro. Reiniciar ou cancelar.
fn resolve_pending_clean(done: &[rollback::Done]) -> Result<()> {
    let info = pending_prompt_info(done, false)?;
    match crate::ui::restore::select_pending_action(&info)? {
        PendingAction::Reboot => {
            arm_pending_cleanup(done)?;
            reboot_now()
        }
        PendingAction::Cancel => cancel_pending_restore(done),
        PendingAction::Nothing => Ok(()),
    }
}

/// Arma o boot-cleanup antes de um reboot que resolve um pending cujo subvol
/// deslocado (`_snapg_undo_*`/`_snapg_discard_*`) precisa ser varrido no
/// próximo boot. O arm do fluxo de restore normal não cobre o gate: se a
/// operação original foi interrompida antes de armar, resolver o pending por
/// aqui deixaria o subvol órfão no top-level para sempre.
fn arm_pending_cleanup(done: &[rollback::Done]) -> Result<()> {
    if !done.iter().any(done_needs_boot_cleanup) {
        return Ok(());
    }
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let _guard = ToplevelMountGuard { path: mount_path.clone() };
    arm_cleanup_for_restore(done, &mount_path)
}

/// Sincronizar o /boot com o destino, ou cancelar. Compartilhado pelo doctor e
/// pelo gate quando o pending precisa provar /boot antes do reboot.
fn resolve_pending_sync(done: &[rollback::Done]) -> Result<()> {
    let info = pending_prompt_info(done, true)?;
    match crate::ui::restore::select_pending_sync_action(&info)? {
        PendingSyncAction::SyncBoot => complete_pending_restore(done),
        PendingSyncAction::Cancel => cancel_pending_restore(done),
        PendingSyncAction::Nothing => Ok(()),
    }
}

/// O /boot já casa com o subvol de destino (o que vai bootar)?
///
/// Em pending com root + FAT32, nunca dá reboot direto: um sync anterior pode ter
/// sido interrompido, ou o /boot pode ter sido alterado por pacman/DKMS antes do
/// reboot. `boot_already_synced` compara vmlinuz/hashes, mas não prova que o
/// initramfs corresponde aos módulos do root de destino em restores de mesmo
/// kernel. Força resync antes de liberar reboot.
///
/// Em /boot não-FAT32 (nativo) é coerente — o kernel vive dentro do snapshot.
fn pending_boot_synced(done: &[rollback::Done]) -> Result<bool> {
    let Some(root) = done.iter().find(|d| d.mountpoint == "/") else {
        return Ok(true);
    };
    if boot::is_fat32() {
        return Ok(false);
    }
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let dest_root = mount_path.join(&root.current_subvol);
    let result = boot::boot_already_synced(&dest_root);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

fn pending_prompt_info(
    done: &[rollback::Done],
    boot_needs_sync: bool,
) -> Result<PendingPromptInfo> {
    let first = done.first().context("pending sem membros")?;
    let root = done.iter().find(|d| d.mountpoint == "/");
    let primary = root.unwrap_or(first);
    let mut destination_kernel = String::from("?");

    if let Some(root) = root {
        let uuid = btrfs::fs_uuid("/")?;
        let mount_path = rollback::toplevel_mount_path(&uuid);
        btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
        let _guard = ToplevelMountGuard { path: mount_path.clone() };
        destination_kernel = boot::kernel_label(&mount_path.join(&root.current_subvol));
    }

    let current_kernel = root
        .map(|_| boot::kernel_label(Path::new("/")))
        .unwrap_or_else(|| String::from("?"));

    Ok(PendingPromptInfo {
        boot_needs_sync,
        undo_regret: done.iter().any(done_is_regret_undo),
        destination_subvol: primary.current_subvol.clone(),
        destination_kernel,
        current_subvol: primary.backup_subvol.clone(),
        current_kernel,
        regret_subvol: rollback::regret_name(&primary.current_subvol),
    })
}

/// Desmonta o top-level ao sair de escopo, mesmo em erro/early-return.
struct ToplevelMountGuard {
    path: PathBuf,
}

impl Drop for ToplevelMountGuard {
    fn drop(&mut self) {
        let _ = btrfs::umount_toplevel(&self.path);
    }
}

/// Diagnóstico de `/boot` contra o subvol de destino de uma restauração pendente
/// (o que vai bootar), não contra o `*_snapg_regret` vivo. No pending o `/` é o
/// chão antigo renomeado; diagnosticar contra ele acusa um falso "difere", já que
/// o `/boot` está coerente com o destino. `Ok(None)` quando não há pending — o
/// caller cai no diagnóstico normal.
pub(crate) fn pending_dest_diagnosis(boot_path: &Path) -> Result<Option<boot::BootDiagnosis>> {
    let configs = snapper::list_configs()?;
    let Some(done) = pending_restore_from_live(&configs)? else {
        return Ok(None);
    };
    let Some(root) = done.iter().find(|d| d.mountpoint == "/") else {
        return Ok(None);
    };
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let _guard = ToplevelMountGuard { path: mount_path.clone() };
    let dest_root = mount_path.join(&root.current_subvol);
    Ok(Some(boot::diagnose_boot(&dest_root, boot_path)?))
}

/// Garante o /boot coerente com o subvol que vai bootar (o destino do restore)
/// e então pergunta se reinicia agora.
fn complete_pending_restore(done: &[rollback::Done]) -> Result<()> {
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let result = (|| -> Result<()> {
        if let Some(root) = done.iter().find(|d| d.mountpoint == "/") {
            let dest_root = mount_path.join(&root.current_subvol);
            boot::sync_fat32_after_restore(&dest_root)
                .context("sincronizar /boot com o destino do restore")?;
        }
        // O fluxo original pode ter sido interrompido antes de armar o
        // cleanup; sem isto, o subvol deslocado sobrevive ao reboot.
        arm_cleanup_for_restore(done, &mount_path)
    })();
    let _ = btrfs::umount_toplevel(&mount_path);
    result?;
    prompt_reboot()
}

fn cancel_pending_restore(done: &[rollback::Done]) -> Result<()> {
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let result = undo_restore_before_reboot(done, &mount_path);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

fn restore_root_only_inner(mount_path: &Path, root_subvol: &str) -> Result<()> {
    let snaps = scan_root_snapshots(mount_path, root_subvol)?;
    if snaps.is_empty() {
        crate::ui::restore::print_no_root_snapshots();
        return Ok(());
    }

    // Deduplica por kernel: o propósito da Opção C é casar o root com o kernel do
    // /boot, e todos os snapshots de um mesmo kernel bootam igual. `snaps` vem
    // ordenado por número desc, então o primeiro de cada kernel é o mais recente.
    // Escolher um ponto-no-tempo específico é assunto do restore completo.
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<crate::ui::restore::RootSnapshotRow> = snaps
        .iter()
        .filter(|s| seen.insert(s.kernel.clone()))
        .map(|s| crate::ui::restore::RootSnapshotRow {
            number: s.number,
            date: s.date.clone(),
            kernel: s.kernel.clone(),
            name: s.name.clone(),
        })
        .collect();

    let current_kernel = boot::running_kernel().unwrap_or_default();
    let Some(number) = crate::ui::restore::select_root_snapshot(&rows, &current_kernel)? else {
        crate::ui::restore::print_cancelled();
        return Ok(());
    };

    // Fase de execução no terminal normal (o picker já saiu do alt screen):
    // o cabeçalho mantém a identidade do snapg até o "Próximo passo".
    header("Restaurar só o /");
    if !confirm(&format!(
        "Restaurar o / para o snapshot #{number}? Troca o root que boota (home e /root ficam intactos)."
    ))? {
        crate::ui::restore::print_cancelled();
        return Ok(());
    }

    execute_restore_root_to_snapshot(mount_path, root_subvol, number)
}

/// Descobre o Regret archived (estado anterior a um restore já efetivado por
/// reboot) no toplevel. O pending (restauração não reiniciada) não entra aqui —
/// é tratado pelo gate em `restore`/`delete`, não como Regret restaurável.
fn discover_regrets(toplevel: &Path, configs: &[String]) -> Result<Option<RegretInfo>> {
    let mut entries = Vec::new();
    for cfg in configs {
        let mp = snapper::config_subvolume(cfg)?;
        let current = btrfs::subvol_relative_path(std::path::Path::new(&mp))
            .with_context(|| format!("descobrir subvol ativo de '{cfg}'"))?;
        let rname = rollback::regret_name(&current);
        let regret_path = toplevel.join(&rname);
        if !regret_path.exists() {
            continue;
        }
        entries.push(RegretEntry {
            config: cfg.clone(),
            mountpoint: mp,
            current_subvol: current,
            regret_subvol: rname,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let creation_time = regret_creation_time(toplevel, &entries);
    // Best-effort: a data normalizada só alimenta nome padrão e dedup visual
    // ("Regret guardado"). Se `date -d` não entender o formato bruto do Btrfs,
    // o Regret continua restaurável; apenas o checkpoint guardado pode aparecer
    // como linha separada em vez de ser agrupado visualmente ao Regret ativo.
    let origin_date = origin_date_from_creation_time(&creation_time).ok();
    Ok(Some(RegretInfo {
        creation_time,
        origin_date,
        saved: false,
        entries,
    }))
}

fn regret_creation_time(toplevel: &Path, entries: &[RegretEntry]) -> String {
    let Some(first) = entries.first() else {
        return String::from("data desconhecida");
    };
    // otime do subvol restaurado (o ativo) = instante do restore: a Fase 1 o
    // cria com create_snapshot. O regret_subvol é o chão antigo renomeado, cujo
    // otime é a data de nascimento daquele subvol (instalação ou restore antigo)
    // — irrelevante pro evento que o usuário associa ao Regret.
    btrfs::subvol_creation_time(&toplevel.join(&first.current_subvol))
        .unwrap_or_else(|_| String::from("data desconhecida"))
}

fn restore_inner(
    groups: &[Group],
    configs: &[String],
    mount_path: &Path,
    regret_policy: RestoreRegretPolicy,
) -> Result<()> {
    let mut regret = discover_regrets(mount_path, configs)?;
    let groups = hide_checkpoint_for_active_regret(groups, regret.as_mut());

    if groups.is_empty() && regret.is_none() {
        crate::ui::restore::print_no_restore_points();
        return Ok(());
    }

    // Wizard interativo no alternate screen; ao sair, executa no terminal normal.
    let kernel_labels = group::kernel_labels(&groups, mount_path);
    let regret_kernel = regret.as_ref().map(|r| regret_kernel_label(r, mount_path));

    loop {
        match select_restore_plan(
            &groups,
            regret.as_ref(),
            &kernel_labels,
            regret_kernel.as_deref(),
            mount_path,
        )? {
            None => {
                crate::ui::restore::print_cancelled();
                return Ok(());
            }
            Some(RestorePlan::Checkpoint(selected)) => {
                if should_warn_fat32(&selected, mount_path) {
                    match crate::ui::restore::confirm_fat32_boot()? {
                        Fat32BootAction::Continue => {}
                        Fat32BootAction::Back => continue,
                        Fat32BootAction::Cancel => {
                            crate::ui::restore::print_cancelled_boot_risk();
                            return Ok(());
                        }
                    }
                }
                return execute_restore_checkpoint(&selected, mount_path, regret_policy);
            }
            Some(RestorePlan::Regret(selected)) => {
                return execute_restore_regret(selected, mount_path);
            }
            Some(RestorePlan::KeepRegret {
                regret,
                description,
            }) => {
                return execute_keep_regret_checkpoint(regret, &description, mount_path);
            }
        }
    }
}

fn hide_checkpoint_for_active_regret(
    groups: &[Group],
    regret: Option<&mut RegretInfo>,
) -> Vec<Group> {
    let Some(regret) = regret else {
        return groups.to_vec();
    };
    let Some(active_date) = regret.origin_date.as_deref() else {
        return groups.to_vec();
    };

    let mut hidden = false;
    let visible: Vec<Group> = groups
        .iter()
        .filter(|g| {
            let matches_active_regret = regret_identity(g) == Some(active_date);
            hidden |= matches_active_regret;
            !matches_active_regret
        })
        .cloned()
        .collect();
    regret.saved = hidden;
    visible
}

/// Identidade de um checkpoint guardado de Regret: a data de origem — chave
/// natural, única (dois restores não ocorrem no mesmo segundo) e imutável (o
/// otime do subvolume preservado). `None` para grupos que não são Regret
/// guardado, ou cujo `date -d` falhou ao normalizar; esses não são agrupados
/// nem deduplicados, apenas aparecem como linha própria.
fn regret_identity(group: &Group) -> Option<&str> {
    group::is_regret_origin(group)
        .then(|| group::origin_date(group))
        .flatten()
}

fn regret_kernel_label(regret: &RegretInfo, toplevel: &Path) -> String {
    let Some(root_e) = regret.entries.iter().find(|e| e.mountpoint == "/") else {
        return "?".to_string();
    };
    boot::kernel_label(&toplevel.join(&root_e.regret_subvol))
}

fn scan_groups_from_toplevel(toplevel: &Path, configs: &[String]) -> Result<Vec<Group>> {
    let mut by_id: HashMap<group::GroupId, Vec<Member>> = HashMap::new();
    for cfg in configs {
        let Some(subvol) = config_snapshot_subvol(cfg)? else {
            continue;
        };
        for member in scan_config_members_from_toplevel(toplevel, &subvol, cfg)? {
            let Some(id) = group::extract_id(&member.snapshot) else {
                continue;
            };
            by_id.entry(id).or_default().push(member);
        }
    }

    let mut groups: Vec<Group> = by_id
        .into_iter()
        .filter_map(|(id, mut members)| {
            if members.len() != configs.len() {
                return None;
            }
            members.sort_by(|a, b| a.config.cmp(&b.config));
            Some(Group { id, members })
        })
        .collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.id));
    Ok(groups)
}

fn config_snapshot_subvol(config: &str) -> Result<Option<String>> {
    let mountpoint = snapper::config_subvolume(config)?;
    if mountpoint == "/" {
        return Ok(boot::default_root_subvol());
    }
    Ok(Some(rollback::base_subvol_of_mountpoint(&mountpoint)?))
}

/// Um snapshot de root varrido direto do toplevel (`@/.snapshots/N/snapshot`),
/// sem snapper — funciona inclusive de dentro de um boot de resgate.
struct RootSnap {
    number: u32,
    kernel: String,
    date: String,
    /// Nome do backup, se foi feito pelo snapgroup (descrição do `info.xml`).
    name: Option<String>,
}

/// Varre os snapshots de root no toplevel, contornando a cegueira do snapper num
/// boot de resgate (`/.snapshots` do snapshot está vazio). Lê kernel e data
/// direto do subvol, e o nome do backup do `info.xml` (só quando é snapgroup).
fn scan_root_snapshots(toplevel: &Path, root_subvol: &str) -> Result<Vec<RootSnap>> {
    let dir = toplevel.join(root_subvol).join(".snapshots");
    let mut snaps = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("ler {}", dir.display()))? {
        let entry = entry?;
        let Some(number) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let src = entry.path().join("snapshot");
        if !src.join("usr/lib/modules").exists() {
            continue; // não é um snapshot de root válido
        }
        snaps.push(RootSnap {
            number,
            kernel: boot::kernel_label(&src),
            date: btrfs::subvol_creation_time(&src).unwrap_or_default(),
            name: snapgroup_backup_name(&entry.path().join("info.xml")),
        });
    }
    // Mais recente primeiro.
    snaps.sort_by_key(|s| std::cmp::Reverse(s.number));
    Ok(snaps)
}

fn scan_config_members_from_toplevel(
    toplevel: &Path,
    subvol: &str,
    config: &str,
) -> Result<Vec<Member>> {
    let dir = toplevel.join(subvol).join(".snapshots");
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut members = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("ler {}", dir.display()))? {
        let entry = entry?;
        let Some(number) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let src = entry.path().join("snapshot");
        let Some(snapshot) = snapshot_from_info_xml(&entry.path().join("info.xml"), &src, number)?
        else {
            continue;
        };
        members.push(Member {
            config: config.to_string(),
            snapshot,
        });
    }
    Ok(members)
}

fn snapshot_from_info_xml(
    info_xml: &Path,
    snapshot_path: &Path,
    number: u32,
) -> Result<Option<snapper::Snapshot>> {
    // Fallback de resgate para o mesmo contrato que `snapper::list` entrega no
    // caminho normal. O Snapper fica cego ao root quando `/` é um snapshot
    // Limine, então este parser manual lê só os campos necessários do info.xml.
    let content = fs::read_to_string(info_xml).with_context(|| format!("ler {}", info_xml.display()))?;
    let Some(group_id) = snapgroup_id_from_info_xml(&content) else {
        return Ok(None);
    };
    let mut userdata = serde_json::Map::new();
    userdata.insert(
        "snapgroup-id".to_string(),
        serde_json::Value::String(group_id),
    );
    if let Some(origin_date) = snapgroup_userdata_value_from_info_xml(&content, "snapgroup-origin-date") {
        userdata.insert(
            "snapgroup-origin-date".to_string(),
            serde_json::Value::String(origin_date),
        );
    }
    Ok(Some(snapper::Snapshot {
        number,
        kind: xml_text(&content, "type").unwrap_or_default(),
        date: xml_text(&content, "date")
            .unwrap_or_else(|| btrfs::subvol_creation_time(snapshot_path).unwrap_or_default()),
        user: xml_text(&content, "user").unwrap_or_default(),
        description: xml_text(&content, "description").unwrap_or_default(),
        cleanup: xml_text(&content, "cleanup").unwrap_or_default(),
        userdata: Some(serde_json::Value::Object(userdata)),
    }))
}

/// Nome de um backup feito pelo snapgroup: a `<description>` do `info.xml`, mas
/// só quando o snapshot tem `snapgroup-id` no userdata (senão é timeline/pacman,
/// sem nome útil). Extração mínima de string — sem crate de XML. `None` se não
/// for snapgroup, o arquivo não existir, ou a descrição for vazia.
fn snapgroup_backup_name(info_xml: &Path) -> Option<String> {
    let content = fs::read_to_string(info_xml).ok()?;
    snapgroup_id_from_info_xml(&content)?;
    xml_text(&content, "description").filter(|val| !val.is_empty())
}

fn snapgroup_id_from_info_xml(content: &str) -> Option<String> {
    if let Some(value) = snapgroup_userdata_value_from_info_xml(content, "snapgroup-id") {
        if is_digits(&value) {
            return Some(value);
        }
        return None;
    }

    snapgroup_id_from_inline_userdata(content)
}

fn snapgroup_userdata_value_from_info_xml(content: &str, wanted_key: &str) -> Option<String> {
    for block in xml_blocks(content, "userdata") {
        let Some(key) = xml_text(block, "key") else {
            continue;
        };
        if key != wanted_key {
            continue;
        }
        return xml_text(block, "value");
    }
    None
}

fn snapgroup_id_from_inline_userdata(content: &str) -> Option<String> {
    let marker = "snapgroup-id=";
    let start = content.find(marker)? + marker.len();
    let id: String = content[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    is_digits(&id).then_some(id)
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_digit())
}

fn xml_blocks<'a>(content: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else {
            break;
        };
        blocks.push(&rest[..end]);
        rest = &rest[end + close.len()..];
    }
    blocks
}

fn xml_text(content: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = content.find(&open)? + open.len();
    let rest = &content[start..];
    let end = rest.find(&close)?;
    Some(unescape_xml(rest[..end].trim()))
}

fn unescape_xml(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }

    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Restaura SÓ o root (`/`) para o snapshot `number`, com o subvol-alvo
/// explícito (`@` do fstab) — preserva `home` e `root_home`. O sync pós-rollback
/// garante consistência do `/boot`: no-op se o snapshot já casa com o `/boot`,
/// senão reescreve. Em falha de sync, bloqueia o reboot (não bricka).
fn execute_restore_root_to_snapshot(
    toplevel: &Path,
    root_subvol: &str,
    number: u32,
) -> Result<()> {
    let src = toplevel
        .join(root_subvol)
        .join(".snapshots")
        .join(number.to_string())
        .join("snapshot");

    boot::ensure_fat32_sync_supported()?;

    let label = btrfs::now_local_label().context("obter label de tempo")?;
    let pb = crate::ui::term::spinner(format!("restaurando / → snapshot #{number}…"));
    let result = rollback::rollback_root_explicit_preserving_regret(toplevel, root_subvol, &src, &label);
    pb.finish_and_clear();
    let done = result.with_context(|| format!("rollback de / para o snapshot #{number}"))?;
    let restored_root = toplevel.join(root_subvol);
    let synced = boot::sync_fat32_after_restore(&restored_root);
    // Depois do sync: o painel de boot limpa a tela e levaria o nome arquivado.
    crate::ui::restore::print_root_restore_done(number, &done);
    if let Err(e) = synced {
        return abort_reboot_boot_desync(
            &restored_root,
            e,
            "verifique /boot manualmente (vmlinuz/initramfs vs /usr/lib/modules \
             do root) antes de reiniciar; não reinicie enquanto não corresponderem.",
        );
    }

    finish_restore_with_undo(&[done], toplevel)
}

/// Decide se o aviso de /boot FAT32 deve aparecer antes do rollback. Se o root
/// participa, o sync de boot roda completo: vmlinuz idêntico não prova que o
/// initramfs casa com o root restaurado (DKMS/hooks/config).
fn should_warn_fat32(group: &Group, toplevel: &Path) -> bool {
    if !boot::is_fat32() {
        return false;
    }
    // Err (detecção falhou) → true: fail-safe mantém o aviso.
    boot_will_change(group, toplevel).unwrap_or(true)
}

/// Ok(true) se o sync pós-rollback vai tocar /boot. Em FAT32, qualquer restore
/// do root exige regenerar o initramfs para fechar o caso de DKMS sem troca de
/// kernel. Ok(false) só para grupos que não restauram root.
fn boot_will_change(group: &Group, _toplevel: &Path) -> Result<bool> {
    Ok(group::root_member(group)?.is_some())
}

fn execute_restore_checkpoint(
    group: &Group,
    mount_path: &Path,
    regret_policy: RestoreRegretPolicy,
) -> Result<()> {
    header("Restauração");
    if group::root_member(group)?.is_some() {
        boot::ensure_fat32_sync_supported()?;
    }

    let pb = crate::ui::term::spinner(format!(
        "restaurando checkpoint {} ({} membros)…",
        group.id,
        group.members.len()
    ));
    let outcome = match regret_policy {
        RestoreRegretPolicy::Update => rollback::rollback_group(group, mount_path),
        RestoreRegretPolicy::PreserveExisting => {
            let label = btrfs::now_local_label().context("obter label de tempo")?;
            rollback::rollback_group_preserving_regret(group, mount_path, &label)
        }
    };
    pb.finish_and_clear();
    match outcome {
        Ok(done) => {
            // Sincroniza kernel/initramfs em /boot (FAT32) com o snapshot restaurado.
            // Em FAT32, falha de sync = /boot descasado do root → reboot bricka o
            // sistema. Bloqueia o reboot em vez de só avisar.
            let synced = match done.iter().find(|d| d.mountpoint == "/") {
                Some(root) => {
                    let restored_root = mount_path.join(&root.current_subvol);
                    boot::sync_fat32_after_restore(&restored_root).map_err(|e| (restored_root, e))
                }
                None => Ok(()),
            };
            // Depois do sync: o painel de boot limpa a tela, e os nomes
            // arquivados precisam ficar à vista, sobretudo se o sync falhou.
            crate::ui::restore::print_checkpoint_rollback_done(group.id, &done);
            if let Err((restored_root, e)) = synced {
                return abort_reboot_boot_desync(
                    &restored_root,
                    e,
                    "rode 'snapg restore' e escolha 'Cancelar a restauração' \
                     para voltar ao sistema bootável atual antes de qualquer reboot.",
                );
            }

            finish_restore_with_undo(&done, mount_path)
        }
        Err(rerr) => {
            handle_partial(group, rerr, mount_path)?;
            bail!("rollback do grupo {} não concluído", group.id)
        }
    }
}

struct CreatedRegretSnapshot {
    config: String,
    number: u32,
    path: PathBuf,
}

fn execute_keep_regret_checkpoint(
    regret: RegretInfo,
    description: &str,
    mount_path: &Path,
) -> Result<()> {
    if let Some(origin_date) = regret.origin_date.as_deref()
        && let Some(group) = trashed_regret_checkpoint(origin_date)?
    {
        let restored = untrash_group(&group);
        if restored > 0 && restored == group.members.len() {
            snapshots::print_untrash_done(1);
            purge_duplicate_regrets_in_trash(group.id, origin_date);
        }
        return Ok(());
    }

    let id = unique_group_id()?;
    let userdata = regret_checkpoint_userdata(id, regret.origin_date.as_deref());
    let pb = crate::ui::term::spinner(format!(
        "guardando Regret como checkpoint {} ({} membros)…",
        id,
        regret.entries.len()
    ));

    let mut created = Vec::new();
    for entry in &regret.entries {
        let number = match snapper::create_with_userdata(&entry.config, description, &userdata)
            .with_context(|| format!("criar checkpoint Regret em '{}'", entry.config))
        {
            Ok(number) => number,
            Err(e) => {
                cleanup_created_regret_snapshots(&created);
                pb.finish_and_clear();
                return Err(e);
            }
        };

        let path = created_snapshot_path(mount_path, entry, number);
        let current = CreatedRegretSnapshot {
            config: entry.config.clone(),
            number,
            path,
        };

        if let Err(e) = replace_created_snapshot_with_regret(mount_path, entry, &current.path)
            .with_context(|| format!("preencher checkpoint Regret em '{}'", entry.config))
        {
            cleanup_created_regret_snapshots(&created);
            cleanup_created_regret_snapshot(&current);
            pb.finish_and_clear();
            return Err(e);
        }

        created.push(current);
    }

    pb.finish_and_clear();
    let mut mountpoints: Vec<String> = regret.entries.into_iter().map(|e| e.mountpoint).collect();
    snapshots::print_save_created(id, description, &mut mountpoints);
    Ok(())
}

fn regret_checkpoint_userdata(id: i64, origin_date: Option<&str>) -> String {
    let mut fields = vec![
        format!("snapgroup-id={id}"),
        "snapgroup-origin=regret".to_string(),
        // Guardar o Regret é uma escolha explícita: o checkpoint nasce fixo.
        format!("{}=0", group::AUTO_KEY),
    ];
    if let Some(date) = origin_date {
        fields.push(format!("snapgroup-origin-date={date}"));
    }
    fields.join(",")
}

fn trashed_regret_checkpoint(origin_date: &str) -> Result<Option<Group>> {
    Ok(group::list_trashed_groups()?
        .into_iter()
        .find(|g| regret_identity(g) == Some(origin_date)))
}

/// Apaga as cópias do Regret `origin_date` na lixeira, menos `keep_id`.
/// Devolve os snapshots apagados.
fn purge_duplicate_regrets_in_trash(keep_id: i64, origin_date: &str) -> usize {
    if sees_half_checkpoints() {
        return 0;
    }
    let Ok(groups) = group::list_trashed_groups() else {
        return 0;
    };
    delete_each(&duplicate_regrets_matching(&groups, keep_id, origin_date))
}

/// Como acima, para todos os Regrets duplicados de `groups`.
fn purge_duplicate_regrets_in_groups(groups: &[Group]) -> usize {
    delete_each(&duplicate_regret_groups(groups))
}

/// Best-effort: apaga cada grupo, ignora as falhas e devolve os snapshots
/// apagados.
fn delete_each(groups: &[&Group]) -> usize {
    groups.iter().map(|g| delete_group_members(g).0).sum()
}

fn duplicate_regrets_matching<'a>(
    groups: &'a [Group],
    keep_id: i64,
    origin_date: &str,
) -> Vec<&'a Group> {
    groups
        .iter()
        .filter(|g| g.id != keep_id)
        .filter(|g| regret_identity(g) == Some(origin_date))
        .collect()
}

fn duplicate_regret_groups(groups: &[Group]) -> Vec<&Group> {
    let mut seen: Vec<&str> = Vec::new();
    let mut duplicates = Vec::new();

    for group in groups {
        let Some(date) = regret_identity(group) else {
            continue;
        };
        if seen.contains(&date) {
            duplicates.push(group);
        } else {
            seen.push(date);
        }
    }

    duplicates
}

fn created_snapshot_path(
    mount_path: &Path,
    entry: &RegretEntry,
    number: u32,
) -> PathBuf {
    let live_path = format!(
        "{}/.snapshots/{}/snapshot",
        entry.mountpoint.trim_end_matches('/'),
        number
    );
    if let Ok(relative) = btrfs::subvol_relative_path(Path::new(&live_path)) {
        return mount_path.join(relative);
    }
    mount_path
        .join(&entry.current_subvol)
        .join(".snapshots")
        .join(number.to_string())
        .join("snapshot")
}

fn replace_created_snapshot_with_regret(
    mount_path: &Path,
    entry: &RegretEntry,
    snapshot_path: &Path,
) -> Result<()> {
    let regret_path = mount_path.join(&entry.regret_subvol);
    if !regret_path.exists() {
        bail!("Regret ausente: {}", regret_path.display());
    }
    if !snapshot_path.exists() {
        bail!("snapshot recém-criado ausente: {}", snapshot_path.display());
    }

    // Snapper não expõe "crie este snapshot a partir daquele subvol". Então
    // criamos a entrada via Snapper para ganhar `info.xml`/userdata/cleanup e
    // substituímos o subvol `snapshot` pelo conteúdo do Regret. A janela entre
    // o delete e o snapshot -r não é atômica: SIGKILL/queda de energia aqui
    // deixa uma entrada Snapper apontando para um subvol ausente. O caller
    // limpa em erro normal; o caso fatal é recuperável apagando a entrada
    // Snapper órfã.
    btrfs::delete_subvolume(snapshot_path)
        .with_context(|| format!("remover snapshot temporário {}", snapshot_path.display()))?;
    btrfs::create_readonly_snapshot(&regret_path, snapshot_path).with_context(|| {
        format!(
            "criar snapshot read-only {} -> {}",
            regret_path.display(),
            snapshot_path.display()
        )
    })
}

fn cleanup_created_regret_snapshots(created: &[CreatedRegretSnapshot]) {
    for item in created {
        cleanup_created_regret_snapshot(item);
    }
}

fn cleanup_created_regret_snapshot(item: &CreatedRegretSnapshot) {
    if snapper::delete(&item.config, item.number).is_ok() {
        return;
    }
    if item.path.exists() && btrfs::is_subvolume(&item.path) {
        let _ = btrfs::delete_subvolume(&item.path);
    }
    if let Some(dir) = item.path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

fn execute_restore_regret(regret: RegretInfo, mount_path: &Path) -> Result<()> {
    header("Restauração");
    if regret.entries.iter().any(|e| e.mountpoint == "/") {
        boot::ensure_fat32_sync_supported()?;
    }

    let done: Vec<rollback::Done> = regret
        .entries
        .into_iter()
        .map(|e| rollback::Done {
            config: e.config,
            mountpoint: e.mountpoint,
            current_subvol: e.current_subvol,
            backup_subvol: e.regret_subvol,
        })
        .collect();

    let label = btrfs::now_local_label().context("obter label de tempo")?;
    rollback::revert_regret(&done, mount_path, &label).context("restaurar regret")?;

    // Sincroniza kernel/initramfs em /boot (FAT32) com o regret restaurado.
    // O resultado sai depois do sync: o painel de boot limpa a tela.
    let root_member = done.iter().find(|d| d.mountpoint == "/");
    let restored_root = root_member.map(|m| mount_path.join(&m.current_subvol));
    let synced = restored_root.as_deref().map_or(Ok(()), boot::sync_fat32_after_restore);
    crate::ui::restore::print_regret_restore_done(done.len());
    if let Some(restored_root_path) = restored_root {
        if let Err(e) = synced {
            return abort_reboot_boot_desync(
                &restored_root_path,
                e,
                "verifique /boot manualmente (vmlinuz/initramfs vs \
                 /usr/lib/modules do root) antes de reiniciar; não reinicie \
                 enquanto não corresponderem.",
            );
        }

        // Arma o cleanup no rootfs RESTAURADO (o que vai bootar).
        match arm_boot_cleanup(&restored_root_path) {
            Ok(()) => crate::ui::restore::print_cleanup_armed(),
            Err(e) => crate::ui::restore::print_cleanup_arm_failed(&e),
        }
    } else {
        match arm_boot_cleanup(Path::new("/")) {
            Ok(()) => crate::ui::restore::print_cleanup_armed(),
            Err(e) => crate::ui::restore::print_cleanup_arm_failed(&e),
        }
    }

    prompt_reboot()
}

fn handle_partial(g: &Group, rerr: RollbackError, mount_path: &Path) -> Result<()> {
    crate::ui::restore::print_partial_failure(g.id, &rerr);

    // Fase 1 falhou: sistema vivo 100% intocado, nenhum regret novo criado.
    if rerr.done.is_empty() {
        return Ok(());
    }

    if !crate::ui::restore::confirm_revert_partial(rerr.done.len())? {
        crate::ui::restore::print_manual_recovery(&rerr.done, mount_path);
        return Ok(());
    }

    if let Err(re) = rollback::revert_partial(&rerr.done, mount_path) {
        crate::ui::restore::print_auto_revert_failed(&re, mount_path);
        return Ok(());
    }

    crate::ui::restore::print_partial_reverted();
    Ok(())
}

pub fn delete(yes: bool, purge: bool) -> Result<()> {
    // Gate: não apagar checkpoints com uma restauração pendente de reboot —
    // resolve antes (concluir ou cancelar).
    let cfg = config::load();
    let configs = snapper::list_configs()?;
    if gate_pending_restore_if_any(&configs)? {
        return Ok(());
    }
    // Só depois do gate: um restore feito do resgate ainda pode precisar do
    // sync do /boot, e a recusa manda reiniciar.
    refuse_from_snapshot_boot()?;

    // Livre lido antes da purga de carona: o que ela solta continua saindo
    // em segundo plano enquanto a tela está aberta, e entra no mesmo
    // "▪ Espaço" do fim em vez de vazar para a medida da seleção.
    let free_before = free_bytes(Path::new("/"));
    // Purga de carona, como no save.
    let purged = purge_expired_trash(&cfg) > 0;

    let groups = group::list_groups()?;

    // -y: opera no mais recente sem TUI (scripting / emergência com --purge).
    // Só checkpoints: backups órfãos sempre passam pela revisão.
    if yes {
        let Some(newest) = groups.first() else {
            snapshots::print_no_groups();
            if purged {
                report_freed(free_before, None, false);
            }
            return Ok(());
        };
        let applied = apply_delete(&[newest], purge);
        // Só o que saiu de fato: uma falha no primeiro membro não apagou nada,
        // uma no segundo já soltou o primeiro.
        if purged || applied.deleted > 0 {
            report_freed(free_before, None, false);
        }
        return applied.error.map_or(Ok(()), Err);
    }

    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let base = SpaceBase { free_before, purged };
    let result = delete_interactive(&configs, &groups, &mount_path, purge, cfg.trash_prune_days, base);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

/// Ponto de partida da medida de espaço do `delete`: o livre antes de tudo e
/// se a purga de carona já apagou algo de vez.
struct SpaceBase {
    free_before: Option<u64>,
    purged: bool,
}

/// Parte do `delete` que precisa do top-level montado: rótulos de kernel,
/// descoberta dos órfãos e a deleção deles, que acontece no próprio top-level.
fn delete_interactive(
    configs: &[String],
    groups: &[Group],
    mount_path: &Path,
    purge: bool,
    trash_days: u64,
    base: SpaceBase,
) -> Result<()> {
    let kernel_labels = group::kernel_labels(groups, mount_path);
    // Falha ao listar órfãos não pode bloquear o delete de checkpoints.
    let orphans = config_base_subvols(configs)
        .and_then(|bases| orphan::find(mount_path, &bases))
        .unwrap_or_else(|e| {
            snapshots::print_orphan_scan_failed(&e);
            Vec::new()
        });
    if groups.is_empty() && orphans.is_empty() {
        snapshots::print_no_groups();
        if base.purged {
            report_freed(base.free_before, None, false);
        }
        return Ok(());
    }

    // A leitura dos metadados (alguns segundos) roda enquanto a lista já está
    // na tela; a estimativa aparece quando ela termina.
    let mut space = SpaceEstimator::start(groups, &orphans, mount_path);
    let mode = delete_ui::Mode::Delete { purge, trash_days };
    let origins = pacman_log::origin_labels(groups);
    let ctx = DeleteContext { groups, kernel_labels: &kernel_labels, origins: &origins, orphans: &orphans, mode, purge_due: &[], recommended: None };
    // Wizard interativo no alternate screen; a ação roda fora, no normal.
    let Some(plan) = delete_ui::select_delete_plan(&ctx, &mut |g, o| space.estimate(g, o))? else {
        snapshots::print_delete_cancelled();
        if base.purged {
            report_freed(base.free_before, None, false);
        }
        return Ok(());
    };
    let chosen_groups: BTreeSet<usize> = plan.groups.iter().copied().collect();
    let chosen_orphans: BTreeSet<usize> = plan.orphans.iter().copied().collect();
    // Sem purge, os checkpoints vão para a lixeira: agora só os backups saem.
    let none = BTreeSet::new();
    let to_trash = !purge && !chosen_groups.is_empty();
    let deletes_selection = !chosen_orphans.is_empty() || (purge && !chosen_groups.is_empty());
    let predicted = space
        .freed(if purge { &chosen_groups } else { &none }, &chosen_orphans)
        .filter(|_| deletes_selection);
    // O que os checkpoints liberam no purge, depois que os órfãos marcados
    // já saíram: o que eles dividem com os órfãos também passa a ser só deles.
    let trash_estimate = if to_trash {
        match (space.freed(&chosen_groups, &chosen_orphans), space.freed(&none, &chosen_orphans)) {
            (Some(all), Some(orphans_only)) => Some(all.data.saturating_sub(orphans_only.data)),
            _ => None,
        }
    } else {
        None
    };

    // Sem purga de carona, o livre é lido agora: o tempo com a tela aberta
    // (downloads, pacman) não entra na medida. Com ela, vale o do início,
    // que a inclui.
    let free_before = if base.purged { base.free_before } else { free_bytes(Path::new("/")) };
    let targets: Vec<&OrphanBackup> = plan.orphans.iter().map(|&i| &orphans[i]).collect();
    let (orphans_deleted, orphan_result) = delete_orphans(&targets, mount_path);
    let groups_chosen: Vec<&Group> = plan.groups.iter().map(|&i| &groups[i]).collect();
    let applied = if groups_chosen.is_empty() { Applied::default() } else { apply_delete(&groups_chosen, purge) };
    let complete = orphan_result.is_ok() && applied.error.is_none() && applied.whole == groups_chosen.len();
    // Só com tudo feito: a estimativa supõe a seleção inteira, órfãos fora.
    if let Some(bytes) = trash_estimate.filter(|_| complete) {
        snapshots::print_trash_space(groups_chosen.len(), bytes, trash_days);
    }

    // Só o que foi apagado de vez libera espaço agora; a lixeira, no purge.
    // Com a purga de carona junto, a previsão cobre só a seleção; com uma
    // falha no meio, ela não vale mais.
    if base.purged || orphans_deleted + applied.deleted > 0 {
        report_freed(free_before, predicted.filter(|_| complete), base.purged);
    }
    orphan_result.and(applied.error.map_or(Ok(()), Err))
}

/// Quanto o relatório espera o btrfs soltar os subvolumes. Um Regret é um
/// root inteiro e pode levar minutos; depois disso mostra o que já voltou.
const FREED_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Espera o btrfs terminar de liberar os blocos (o delete de subvolume é
/// assíncrono), até `FREED_WAIT`, e mostra o espaço livre antes e depois. Os
/// dois `sync` valem para o filesystem inteiro, então `/` serve sem montar o
/// top-level. Sem terminal (script, cron) espera do mesmo jeito, para quem
/// lê o `df` em seguida, mas não mostra nada.
/// `partial`: o comando apagou mais do que a previsão cobre.
fn report_freed(free_before: Option<u64>, predicted: Option<space::Freed>, partial: bool) {
    let tty = crate::ui::term::stdout_is_tty();
    let pb = tty.then(|| crate::ui::term::spinner("aguardando o btrfs liberar o espaço…".to_string()));
    let toplevel = Path::new("/");
    let synced = wait_with_limit(btrfs_command(&["subvolume", "sync"], toplevel), FREED_WAIT);
    // O subvolume sync só espera o subvolume sumir; os blocos que ele soltou
    // voltam ao livre quando a transação seguinte é gravada.
    let committed = wait_with_limit(btrfs_command(&["filesystem", "sync"], toplevel), FREED_WAIT);
    if let Some(pb) = pb {
        pb.finish_and_clear();
    }
    if !tty {
        return;
    }
    let (Some(before), Some(after)) = (free_before, free_bytes(Path::new("/"))) else {
        return;
    };
    snapshots::print_space_freed(before, after, predicted, partial, synced && committed);
}

/// `btrfs <args> <path>` mudo: a saída e os erros dele cairiam no meio do
/// spinner. O resultado vale pelo código de saída.
fn btrfs_command(args: &[&str], path: &Path) -> std::process::Command {
    let mut command = std::process::Command::new("btrfs");
    command
        .args(args)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// Roda `command` com prazo: `true` se terminou bem a tempo. No prazo, mata o
/// processo e devolve `false` (no caso do sync, a deleção segue no kernel).
fn wait_with_limit(mut command: std::process::Command, limit: std::time::Duration) -> bool {
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Espaço livre para o usuário em `path` (statvfs), se legível.
fn free_bytes(path: &Path) -> Option<u64> {
    disk_bytes(path).map(|(_, free)| free)
}

/// `(total, livre para o usuário)` do filesystem de `path` (statvfs), se legível.
fn disk_bytes(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: caminho C válido e statvfs preenchido quando devolve 0.
    if unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: inicializado acima.
    let st = unsafe { st.assume_init() };
    Some((st.f_blocks * st.f_frsize, st.f_bavail * st.f_frsize))
}

/// Estimativa da tela de delete: lê os metadados numa thread e, quando pronta,
/// responde qualquer seleção somando o que só ela possui.
struct SpaceEstimator {
    scan: Option<std::thread::JoinHandle<Result<space::SpaceMap>>>,
    map: Option<std::result::Result<space::SpaceMap, String>>,
    group_ids: SubvolIds,
    orphan_ids: SubvolIds,
    /// Por checkpoint: da lixeira (só no `space`), não fixo ou fixo.
    kinds: Vec<Kind>,
}

impl SpaceEstimator {
    fn start(groups: &[Group], orphans: &[OrphanBackup], toplevel: &Path) -> Self {
        let ids = subvol_ids(groups, orphans, toplevel);
        let (group_ids, orphan_ids, map, scan) = match ids {
            Ok((g, o)) => {
                let scan = btrfs::fs_device("/").map(|device| {
                    std::thread::spawn(move || space::scan(Path::new(&device)))
                });
                match scan {
                    Ok(handle) => (g, o, None, Some(handle)),
                    Err(e) => (g, o, Some(Err(format!("{e:#}"))), None),
                }
            }
            Err(e) => (Vec::new(), Vec::new(), Some(Err(format!("{e:#}"))), None),
        };
        let kinds = groups.iter().map(checkpoint_kind).collect();
        Self { scan, map, group_ids, orphan_ids, kinds }
    }

    fn ids_of(&self, groups: &BTreeSet<usize>, kind: Kind) -> Vec<u64> {
        groups.iter().filter(|&&i| self.kinds[i] == kind).flat_map(|&i| self.group_ids[i].iter().copied()).collect()
    }

    fn estimate(&mut self, groups: &BTreeSet<usize>, orphans: &BTreeSet<usize>) -> Estimate {
        if self.scan.as_ref().is_some_and(|h| h.is_finished()) {
            let handle = self.scan.take().expect("scan existe");
            self.map = Some(match handle.join() {
                Ok(Ok(map)) => Ok(map),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("leitura dos metadados falhou".to_string()),
            });
        }
        let map = match &self.map {
            None => return Estimate::Pending,
            Some(Err(reason)) => return Estimate::Unavailable(reason.clone()),
            Some(Ok(map)) => map,
        };
        // Cada tipo entra sobre os anteriores: o que ele acrescenta é a parte
        // dele. Assim as partes somam o total da seleção. Só dados: é o que
        // volta ao livre do `df`.
        let mut ids = self.ids_of(groups, Kind::Trash);
        let trash = map.freed(&ids).data;
        ids.extend(orphans.iter().flat_map(|&i| self.orphan_ids[i].iter().copied()));
        let with_orphans = map.freed(&ids).data;
        ids.extend(self.ids_of(groups, Kind::Auto));
        let with_auto = map.freed(&ids).data;
        ids.extend(self.ids_of(groups, Kind::Snapper));
        let with_snapper = map.freed(&ids).data;
        ids.extend(self.ids_of(groups, Kind::Fixed));
        let all = map.freed(&ids);
        Estimate::Ready {
            trash,
            orphans: with_orphans.saturating_sub(trash),
            auto: with_auto.saturating_sub(with_orphans),
            snapper: with_snapper.saturating_sub(with_auto),
            fixed: all.data.saturating_sub(with_snapper),
            metadata: all.metadata,
            scanned: map.stats.data_bytes,
        }
    }

    /// Dados e metadados que saem com a seleção, se a leitura terminou.
    fn freed(&mut self, groups: &BTreeSet<usize>, orphans: &BTreeSet<usize>) -> Option<space::Freed> {
        let Estimate::Ready { .. } = self.estimate(groups, orphans) else {
            return None;
        };
        let Some(Ok(map)) = &self.map else {
            return None;
        };
        let ids: Vec<u64> = orphans
            .iter()
            .flat_map(|&i| self.orphan_ids[i].iter().copied())
            .chain(groups.iter().flat_map(|&i| self.group_ids[i].iter().copied()))
            .collect();
        Some(map.freed(&ids))
    }
}

/// Por item da tela, os tree ids dos seus subvolumes.
type SubvolIds = Vec<Vec<u64>>;

/// Tree id de cada membro de checkpoint e de cada subvolume órfão.
fn subvol_ids(
    groups: &[Group],
    orphans: &[OrphanBackup],
    toplevel: &Path,
) -> Result<(SubvolIds, SubvolIds)> {
    let group_ids = groups.iter().map(|g| group_subvol_ids(g, toplevel)).collect::<Result<_>>()?;
    let orphan_ids = orphans.iter().map(|o| orphan_subvol_ids(o, toplevel)).collect::<Result<_>>()?;
    Ok((group_ids, orphan_ids))
}

fn group_subvol_ids(g: &Group, toplevel: &Path) -> Result<Vec<u64>> {
    g.members.iter().map(|m| btrfs::subvol_id(&rollback::member_snapshot_path(m, toplevel)?)).collect()
}

fn orphan_subvol_ids(o: &OrphanBackup, toplevel: &Path) -> Result<Vec<u64>> {
    o.subvols.iter().map(|name| btrfs::subvol_id(&toplevel.join(name))).collect()
}

fn config_base_subvols(configs: &[String]) -> Result<Vec<String>> {
    let mut bases = Vec::new();
    for cfg in configs {
        if let Some(base) = config_snapshot_subvol(cfg)? {
            bases.push(base);
        }
    }
    Ok(bases)
}

/// Apaga cada backup escolhido. Um subvolume que falha é reportado e o resto
/// segue: cada backup é independente, e o erro diz qual ficou.
/// Devolve os subvolumes apagados e o erro, se algum órfão ficou pela metade.
fn delete_orphans(targets: &[&OrphanBackup], toplevel: &Path) -> (usize, Result<()>) {
    let mut failed = 0;
    let mut deleted = 0;
    for orphan in targets {
        let mut ok = true;
        for name in &orphan.subvols {
            match btrfs::delete_subvolume_tree(toplevel, name) {
                Ok(()) => deleted += 1,
                Err(e) => {
                    snapshots::print_orphan_delete_failed(name, &e);
                    ok = false;
                }
            }
        }
        if ok {
            snapshots::print_orphan_deleted(orphan);
            continue;
        }
        failed += 1;
    }
    if failed > 0 {
        return (deleted, Err(anyhow::anyhow!("{failed} backup(s) órfão(s) não apagado(s) por inteiro")));
    }
    (deleted, Ok(()))
}

/// O que `apply_delete` fez: snapshots apagados de vez (com purge), grupos
/// que foram por inteiro (apagados ou marcados) e a falha que parou o laço.
#[derive(Default)]
struct Applied {
    deleted: usize,
    whole: usize,
    error: Option<anyhow::Error>,
}

/// Purge = deleção permanente imediata (irreversível). Senão move pra lixeira,
/// reversível até o purge automático após `TRASH_PRUNE_DAYS`.
fn apply_delete(targets: &[&Group], purge: bool) -> Applied {
    let mut applied = Applied::default();
    if purge {
        for g in targets {
            let (n, result) = delete_group(g);
            applied.deleted += n;
            if let Err(e) = result {
                applied.error = Some(e);
                return applied;
            }
            applied.whole += 1;
        }
        return applied;
    }
    let trash_epoch = match epoch_now() {
        Ok(epoch) => epoch,
        Err(e) => {
            applied.error = Some(e);
            return applied;
        }
    };
    let mut moved = 0;
    for g in targets {
        let marked = trash_group(g, trash_epoch, TrashReason::Manual);
        if marked > 0 {
            moved += 1;
        }
        if marked == g.members.len() {
            applied.whole += 1;
        }
    }
    if moved > 0 {
        snapshots::print_trash_done(moved);
    }
    applied
}

/// Como `delete_group_members`, e anuncia o grupo quando ele sai inteiro.
fn delete_group(g: &Group) -> (usize, Result<()>) {
    let (deleted, result) = delete_group_members(g);
    if result.is_ok() {
        snapshots::print_delete_done(g);
    }
    (deleted, result)
}

/// Apaga os membros na ordem e para no primeiro erro. Devolve os snapshots
/// que saíram mesmo assim: os de antes do erro já liberaram espaço.
fn delete_group_members(g: &Group) -> (usize, Result<()>) {
    let mut deleted = 0;
    for m in &g.members {
        let result = snapper::delete(&m.config, m.snapshot.number)
            .with_context(|| format!("apagar {} #{}", m.config, m.snapshot.number));
        if let Err(e) = result {
            return (deleted, Err(e));
        }
        deleted += 1;
    }
    (deleted, Ok(()))
}

/// Gestão da lixeira: lista grupos marcados e oferece restaurar (volta ao pool)
/// ou apagar de vez. Não gateia pending — flip de userdata e delete de
/// snapshots na lixeira não tocam a máquina de restauração pendente.
pub fn trash() -> Result<()> {
    // Mesma ordem do `delete`.
    if gate_pending_restore_if_any(&snapper::list_configs()?)? {
        return Ok(());
    }
    refuse_from_snapshot_boot()?;
    let cfg = config::load();
    let all_trashed = group::list_trashed_groups()?;
    if all_trashed.is_empty() {
        snapshots::print_trash_empty();
        return Ok(());
    }
    let groups = dedup_trashed_regret_groups(&all_trashed);

    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let kernel_labels = group::kernel_labels(&groups, &mount_path);

    use crate::ui::trash::TrashAction;
    // A leitura dos metadados só começa quando "Apagar de vez" pede a primeira
    // estimativa: restaurar ou sair não pagam os segundos de I/O. Os ids dos
    // subvolumes saem do top-level montado; a leitura em si vai direto no
    // dispositivo e não depende dele. Cada Regret leva junto as cópias
    // escondidas, que o "Apagar de vez" também apaga.
    let estimated = with_hidden_duplicates(&groups, &all_trashed);
    let mut space: Option<SpaceEstimator> = None;
    let selection = crate::ui::trash::select_trash_action(
        &groups,
        &kernel_labels,
        cfg.trash_prune_days,
        &mut |g, o| space.get_or_insert_with(|| SpaceEstimator::start(&estimated, &[], &mount_path)).estimate(g, o),
    );
    let predicted = match (&selection, space.as_mut()) {
        (Ok(Some(TrashAction::Purge(indices))), Some(space)) => {
            space.freed(&indices.iter().copied().collect(), &BTreeSet::new())
        }
        _ => None,
    };
    drop(space);
    let _ = btrfs::umount_toplevel(&mount_path);
    match selection? {
        None => {
            snapshots::print_trash_cancelled();
            Ok(())
        }
        Some(TrashAction::Restore(indices)) => {
            // Restaurar um Regret apaga de vez as cópias dele na lixeira.
            let free_before = free_bytes(Path::new("/"));
            let mut restored = 0;
            let mut duplicates = 0;
            for i in indices {
                let g = &groups[i];
                let restored_members = untrash_group(g);
                if restored_members > 0 && restored_members == g.members.len() {
                    restored += 1;
                    if let Some(date) = regret_identity(g) {
                        duplicates += purge_duplicate_regrets_in_trash(g.id, date);
                    }
                }
            }
            if restored > 0 {
                snapshots::print_untrash_done(restored);
            }
            if duplicates > 0 {
                report_freed(free_before, None, false);
            }
            Ok(())
        }
        Some(TrashAction::Purge(indices)) => {
            let free_before = free_bytes(Path::new("/"));
            let mut deleted = 0;
            let mut result = Ok(());
            for i in indices {
                let g = &groups[i];
                let date = regret_identity(g).map(str::to_string);
                let (n, group_result) = delete_group(g);
                deleted += n;
                if let Err(e) = group_result {
                    result = Err(e);
                    break;
                }
                if let Some(date) = date {
                    deleted += purge_duplicate_regrets_in_trash(g.id, &date);
                }
            }
            // A previsão é da seleção inteira: com uma falha no meio, não vale.
            if deleted > 0 {
                report_freed(free_before, predicted.filter(|_| result.is_ok()), false);
            }
            result
        }
    }
}

/// `visible` com os membros das cópias escondidas de cada Regret somados ao
/// grupo que aparece: para a estimativa, apagar o visível apaga todas.
fn with_hidden_duplicates(visible: &[Group], all: &[Group]) -> Vec<Group> {
    visible
        .iter()
        .map(|g| {
            let mut merged = g.clone();
            if let Some(date) = regret_identity(g) {
                for dup in duplicate_regrets_matching(all, g.id, date) {
                    merged.members.extend(dup.members.iter().cloned());
                }
            }
            merged
        })
        .collect()
}

fn dedup_trashed_regret_groups(groups: &[Group]) -> Vec<Group> {
    let mut seen: Vec<&str> = Vec::new();
    let mut visible = Vec::new();

    for group in groups {
        if let Some(date) = regret_identity(group) {
            if seen.contains(&date) {
                continue;
            }
            seen.push(date);
        }

        visible.push(group.clone());
    }

    visible
}

/// Tira o grupo da lixeira. Best-effort por membro, como `trash_group`.
fn untrash_group(g: &Group) -> usize {
    let mut ok = 0;
    for m in &g.members {
        match snapper::untrash(&m.config, m.snapshot.number, g.id) {
            Ok(()) => ok += 1,
            Err(e) => snapshots::print_untrash_member_failed(&m.config, m.snapshot.number, &e),
        }
    }
    ok
}

pub fn list() -> Result<()> {
    clear_screen();
    let groups = group::list_groups()?;

    let configs = snapper::list_configs()?;
    if groups.is_empty() && configs.is_empty() {
        snapshots::print_no_groups();
        return Ok(());
    }

    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;

    let result = (|| -> Result<()> {
        if pending_restore_from_live(&configs)?.is_some() {
            snapshots::print_pending_restore_status();
        }
        let mut regret = discover_regrets(&mount_path, &configs)?;
        let groups = hide_checkpoint_for_active_regret(&groups, regret.as_mut());
        let mut printed_regret = false;
        if let Some(r) = regret {
            let kernel = regret_kernel_label(&r, &mount_path);
            snapshots::print_regret_status(&r.creation_time, &kernel, r.saved);
            printed_regret = true;
        }

        if groups.is_empty() {
            snapshots::print_no_groups();
        } else {
            let kernel_labels = group::kernel_labels(&groups, &mount_path);
            snapshots::print_groups(&groups, &kernel_labels, !printed_regret)?;
        }
        Ok(())
    })();

    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

const BOOT_CLEANUP_UNIT: &str = "snapg-cleanup.service";

fn arm_boot_cleanup(root_fs: &Path) -> Result<()> {
    let root_arg = format!("--root={}", root_fs.display());
    let out = std::process::Command::new("systemctl")
        .args([&root_arg, "enable", BOOT_CLEANUP_UNIT])
        .output()
        .context("invocar systemctl enable")?;
    if !out.status.success() {
        bail!(
            "systemctl enable {BOOT_CLEANUP_UNIT}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn disarm_boot_cleanup() -> Result<()> {
    let out = std::process::Command::new("systemctl")
        .args(["disable", BOOT_CLEANUP_UNIT])
        .output()
        .context("invocar systemctl disable")?;
    if !out.status.success() {
        bail!(
            "systemctl disable {BOOT_CLEANUP_UNIT}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Subcomando interno chamado pelo `snapg-cleanup.service` no boot.
/// Apaga sobras pós-restore no top-level e desarma o serviço.
/// Output vai pro journal (stdout/stderr capturados pelo systemd).
pub fn boot_clean() -> Result<()> {
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;

    let result = boot_clean_inner(&mount_path);
    let _ = btrfs::umount_toplevel(&mount_path);
    result?;

    // Desarma o serviço — independente de ter sobras ou não.
    if let Err(e) = disarm_boot_cleanup() {
        crate::ui::boot_clean::print_disarm_failed(&e);
    }
    Ok(())
}

fn boot_clean_inner(mount_path: &Path) -> Result<()> {
    let targets = discover_boot_cleanup_targets(mount_path)?;
    if targets.is_empty() {
        crate::ui::boot_clean::print_no_cleanup_targets();
        return Ok(());
    }

    let total = targets.len();
    let mut ok = 0usize;
    for (name, _path) in &targets {
        match btrfs::delete_subvolume_tree(mount_path, name) {
            Ok(()) => {
                crate::ui::boot_clean::print_cleanup_target_removed(name);
                ok += 1;
            }
            Err(e) => crate::ui::boot_clean::print_cleanup_target_remove_failed(name, &e),
        }
    }
    crate::ui::boot_clean::print_cleanup_summary(ok, total);
    Ok(())
}

/// Descobre sobras pós-restore no toplevel:
/// - `_snapg_discard_*`, deixados pelo doctor/restore preservando Regret.
/// - `_snapg_undo_*`, deixados por `revert_regret`.
fn discover_boot_cleanup_targets(toplevel: &Path) -> Result<Vec<(String, std::path::PathBuf)>> {
    let cfg_map = config_subvol_map()?;
    let mut found = Vec::new();
    for entry in fs::read_dir(toplevel).context("ler toplevel pra descobrir sobras pós-restore")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        for (_, _, current) in &cfg_map {
            let discard_prefix = rollback::discard_prefix(current);
            let undo_prefix = rollback::undo_prefix(current);
            if name.starts_with(&discard_prefix) || name.starts_with(&undo_prefix) {
                found.push((name, entry.path()));
                break;
            }
        }
    }
    Ok(found)
}

/// Mapeia config → (mountpoint, current_subvol).
fn config_subvol_map() -> Result<Vec<(String, String, String)>> {
    let mut out = Vec::new();
    for cfg in snapper::list_configs()? {
        let mp = snapper::config_subvolume(&cfg)?;
        let current = btrfs::subvol_relative_path(Path::new(&mp))
            .with_context(|| format!("descobrir subvol ativo de '{cfg}'"))?;
        out.push((cfg, mp, current));
    }
    Ok(out)
}

fn epoch_now() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("epoch agora")?
        .as_secs() as i64)
}

/// Id de grupo = epoch em segundos, avançado até não colidir. Dois saves no
/// mesmo segundo (script) se fundiriam num grupo só, com dois membros por
/// config; o restore desse grupo se atropela na fase de commit.
fn unique_group_id() -> Result<i64> {
    let used = group::all_group_ids()?;
    let mut id = epoch_now()?;
    while used.contains(&id) {
        id += 1;
    }
    Ok(id)
}

/// Só uma restauração pendente que troca o `/` descasa /boot e módulos. Um
/// pending só de `/home` não muda o root que recebe os módulos novos.
fn pending_restore_swaps_root() -> Result<bool> {
    let configs = snapper::list_configs()?;
    let pending = pending_restore_from_live(&configs)?.unwrap_or_default();
    Ok(pending.iter().any(|d| d.mountpoint == "/"))
}

/// O que o `space` separa no disco, com os tree ids de cada item.
struct SpaceTargets {
    trashed: Vec<Group>,
    trashed_ids: SubvolIds,
    groups: Vec<Group>,
    group_ids: SubvolIds,
    orphans: Vec<OrphanBackup>,
    orphan_ids: SubvolIds,
    /// Do Snapper, sem marca do snapgroup: pares do snap-pac e avulsos.
    snapper: Vec<Group>,
    snapper_ids: SubvolIds,
    /// Um por item de `snapper`: o `pacman.log` prova que o snap-pac o fez.
    snap_pac: Vec<bool>,
    /// O snap-pac ainda pode fazer os snapshots do pacman, e limpa os dele.
    snap_pac_runs: bool,
    /// O resto: o Regret e o que as proteções tiraram dos órfãos.
    others: Vec<u64>,
    /// Em uso agora: nunca recomendados.
    mounted: HashSet<u64>,
    /// Todos os subvolumes do disco, para saber se algo mudou desde a leitura.
    all: BTreeSet<u64>,
    /// O que não deu para ler: fica fora de tudo acima e não pode ser apagado.
    skipped: Vec<String>,
}

/// `snapg space`: divide o disco entre o sistema atual e cada tipo de snapshot,
/// recomenda o que apagar e mostra os itens que mais liberam. Só lê e imprime;
/// num terminal, Enter confirma os recomendados e `e` abre a lista (`space_clean`).
pub fn space() -> Result<()> {
    let (total, free) = disk_bytes(Path::new("/")).context("ler o tamanho do disco")?;
    // A leitura demora: num terminal, o disco aparece antes dela.
    if crate::ui::term::stdout_is_tty() {
        space_ui::print_disk(total, free);
    }
    if has_pending_restore()? {
        bail!(
            "há uma restauração aguardando reboot, e até lá os checkpoints não podem ser lidos.\n  \
             Rode 'snapg doctor' para concluir ou cancelar."
        );
    }
    let device = btrfs::fs_device("/")?;
    let rescue = booted_from_snapshot()?;
    space_ui::print_reading();
    let read = read_space(Path::new(&device));
    space_ui::clear_reading();
    let (targets, scanned) = read?;
    // Medido de novo: durante a leitura o btrfs pode ter liberado espaço.
    let (total, free) = disk_bytes(Path::new("/")).context("ler o tamanho do disco")?;
    space_ui::print_disk(total, free);
    let now = epoch_now()?;
    let plan = recommend(&targets, now);
    let freed = |ids: &[u64]| scanned.as_ref().map_or(0, |map| map.freed(ids).data);
    let trashed_fixed =
        plan.groups.iter().filter(|&&i| targets.trashed.get(i).is_some_and(|g| !group::is_auto(g))).count();
    let mut report = space_ui::Report {
        total,
        free,
        slices: Vec::new(),
        recommended: recommended_slices(&targets, &plan, freed),
        kept: kept_autos(&targets, &plan),
        old_fixed: old_fixed(&targets, &plan, now, freed),
        trashed_fixed,
        rescue,
        items: Vec::new(),
    };
    match &scanned {
        Ok(map) => {
            let disk = DiskUse {
                used: total.saturating_sub(free),
                data: map.stats.data_bytes,
                reserved: map.stats.reserved_bytes,
                dying: map.stats.dead_subvolumes,
            };
            report.slices = space_slices(&targets, &disk, freed);
            report.items = space_items(&targets, freed);
            space_ui::print_report(&report);
        }
        Err(e) => space_ui::print_unavailable(e, &report),
    }
    space_ui::print_skipped(&targets.skipped);
    if rescue || targets.is_empty() {
        return Ok(());
    }
    let next = space_ui::wait_choice(plan != DeletePlan::default())?;
    if next == space_ui::Next::Quit {
        return Ok(());
    }

    // A tela acima não segura o lock. Daqui em diante algo pode ser apagado:
    // com o lock, tudo é relido, e a lista não depende do que estava na tela.
    let _lock = lock::acquire()?;
    if gate_pending_restore_if_any(&snapper::list_configs()?)? {
        return Ok(());
    }
    with_toplevel(|toplevel| {
        let fresh = space_targets(toplevel)?;
        // Sem a leitura, a tela tenta de novo em segundo plano.
        let map = scanned.ok().filter(|map| map.is_recent() && map.matches(&fresh.all));
        space_clean(&device, toplevel, fresh, map, next)
    })
}

/// Lista e leitura do disco juntas: a leitura leva segundos e não depende da
/// lista. Um subvolume criado ou apagado no meio (hook do pacman) deixa as duas
/// diferentes: repete, e se não assentar os tamanhos ficam de fora.
fn read_space(device: &Path) -> Result<(SpaceTargets, Result<space::SpaceMap>)> {
    const ATTEMPTS: usize = 3;
    let mut attempt = 1;
    loop {
        let (targets, scanned) = std::thread::scope(|scope| {
            let scan = scope.spawn(|| space::scan(device));
            let targets = with_toplevel(space_targets);
            let scanned = scan.join().unwrap_or_else(|_| Err(anyhow::anyhow!("leitura dos metadados falhou")));
            (targets, scanned)
        });
        let targets = targets?;
        if !scanned.as_ref().is_ok_and(|map| !map.matches(&targets.all)) {
            return Ok((targets, scanned));
        }
        if attempt == ATTEMPTS {
            return Ok((targets, Err(anyhow::anyhow!("os subvolumes mudaram durante a leitura"))));
        }
        attempt += 1;
        // A leitura vai direto no disco, e um delete recente só chega lá no
        // próximo commit do btrfs.
        wait_with_limit(btrfs_command(&["filesystem", "sync"], Path::new("/")), FREED_WAIT);
    }
}

/// Boot por um snapshot (resgate) em que o Snapper não vê os checkpoints do
/// root: cada grupo aparece só com `/home` e `/root`, e apagá-lo deixaria a
/// metade do root para trás. Não depende do fstab, que pode não dizer o
/// subvolume de `/`. O root que um restore deixou montado até o reboot também
/// perdeu o `.snapshots`, mas é o caso do gate de pending.
fn booted_from_snapshot() -> Result<bool> {
    if !root_checkpoints_hidden()? {
        return Ok(false);
    }
    // Sem conseguir ler o nome do root, vale o que se vê: escondidos.
    let restored = btrfs::subvol_relative_path(Path::new("/")).is_ok_and(|live| pending_current_subvol(&live).is_some());
    Ok(!restored)
}

/// O `.snapshots` aninhado não entra num snapshot: no lugar dele fica um
/// diretório vazio. Montado pelo fstab (`@snapshots`), ele aparece inteiro, e
/// num boot normal ele está sempre lá.
fn root_checkpoints_hidden() -> Result<bool> {
    let mut root_config = false;
    for cfg in snapper::list_configs()? {
        root_config |= snapper::config_subvolume(&cfg)? == "/";
    }
    Ok(root_config && !btrfs::is_subvolume(Path::new("/.snapshots")))
}

/// `delete` e `trash`: num boot por snapshot, recusa antes de tocar em algo.
fn refuse_from_snapshot_boot() -> Result<()> {
    if !booted_from_snapshot()? {
        return Ok(());
    }
    bail!(
        "o sistema foi iniciado por um snapshot, e daqui os checkpoints aparecem sem o /.\n  \
         Mexer neles agora deixaria cada um pela metade. Reinicie no sistema normal e repita."
    )
}

/// Para as limpezas que rodam sozinhas (retenção, purga da lixeira): na dúvida,
/// não limpa. O próximo save no sistema normal faz o que ficou.
fn sees_half_checkpoints() -> bool {
    booted_from_snapshot().unwrap_or(true)
}

/// Roda `f` com o top-level montado e desmonta depois, com erro ou sem.
fn with_toplevel<T>(f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let result = f(&mount_path);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

impl SpaceTargets {
    /// Nada que o snapg saiba apagar.
    fn is_empty(&self) -> bool {
        self.trashed.is_empty() && self.groups.is_empty() && self.orphans.is_empty() && self.snapper.is_empty()
    }
}

fn space_targets(toplevel: &Path) -> Result<SpaceTargets> {
    let group::Listing { live: groups, trashed: all_trashed, foreign } = group::list_everything()?;
    let foreign = on_the_root_disk(foreign)?;
    // Como na tela da lixeira: cada Regret leva junto as cópias escondidas.
    let trashed = with_hidden_duplicates(&dedup_trashed_regret_groups(&all_trashed), &all_trashed);
    let mut skipped = Vec::new();
    // Como no `delete`: falha ao listar órfãos não bloqueia os checkpoints.
    let orphans = config_base_subvols(&snapper::list_configs()?)
        .and_then(|bases| orphan::find(toplevel, &bases))
        .unwrap_or_else(|e| {
            skipped.push(format!("backups órfãos ({e:#})"));
            Vec::new()
        });
    let name = |g: &Group| group::description(g).to_string();
    let (groups, group_ids) = keep_readable(groups, |g| group_subvol_ids(g, toplevel), name, &mut skipped);
    let (trashed, trashed_ids) = keep_readable(trashed, |g| group_subvol_ids(g, toplevel), name, &mut skipped);
    let (orphans, orphan_ids) =
        keep_readable(orphans, |o| orphan_subvol_ids(o, toplevel), |o| o.subvols.join(" "), &mut skipped);
    let (snapper, snapper_ids) = keep_readable(foreign, foreign_subvol_ids, name, &mut skipped);
    let snap_pac_runs = pacman_hooks::snap_pac_may_run(&pacman_hooks::Dirs::system_default());
    let mounted: HashSet<u64> = btrfs::mounted_subvol_ids()?.into_iter().collect();
    // Montado (`/mnt`, para copiar algo): em uso, então nem aparece.
    let (snapper, snapper_ids) = drop_mounted(snapper, snapper_ids, &mounted);
    let made = pacman_log::snap_pac_snapshots();
    let snap_pac = snapper.iter().map(|g| group::is_snap_pac(g, &made)).collect();
    let subvols = btrfs::all_subvolumes(toplevel)?;
    // Um snapshot montado está em uso: conta como sistema.
    let mut claimed = mounted.clone();
    claimed.extend([&group_ids, &orphan_ids, &trashed_ids, &snapper_ids].into_iter().flatten().flatten());
    let others = other_snapshots(&subvols, &claimed);
    let all = subvols.iter().map(|(id, _)| *id).collect();
    Ok(SpaceTargets {
        trashed,
        trashed_ids,
        groups,
        group_ids,
        orphans,
        orphan_ids,
        snapper,
        snapper_ids,
        snap_pac,
        snap_pac_runs,
        others,
        mounted,
        all,
        skipped,
    })
}

/// Uma config do Snapper pode estar em outro disco, btrfs ou não: os ids dela se confundiriam
/// com os do disco de `/`, e apagar lá não libera nada aqui. O que não dá para
/// abrir segue, e vai para `skipped` ao ler os ids.
fn on_the_root_disk(mut foreign: Vec<Group>) -> Result<Vec<Group>> {
    let root = btrfs::fs_id(Path::new("/"))?;
    let mut other_disk: HashMap<String, bool> = HashMap::new();
    for m in foreign.iter().flat_map(|g| &g.members) {
        if !other_disk.contains_key(&m.config) {
            let base = snapper::config_subvolume(&m.config)?;
            other_disk.insert(m.config.clone(), btrfs::fs_id(Path::new(&base)).is_ok_and(|id| id != root));
        }
    }
    foreign.retain(|g| g.members.iter().all(|m| !other_disk[&m.config]));
    Ok(foreign)
}

fn drop_mounted(items: Vec<Group>, ids: SubvolIds, mounted: &HashSet<u64>) -> (Vec<Group>, SubvolIds) {
    items.into_iter().zip(ids).filter(|(_, ids)| !ids.iter().any(|id| mounted.contains(id))).unzip()
}

fn foreign_path(m: &Member) -> Result<PathBuf> {
    let base = snapper::config_subvolume(&m.config)?;
    Ok(Path::new(&base).join(format!(".snapshots/{}/snapshot", m.snapshot.number)))
}

fn foreign_subvol_ids(g: &Group) -> Result<Vec<u64>> {
    g.members.iter().map(|m| btrfs::subvol_id(&foreign_path(m)?)).collect()
}

/// Apaga um item do Snapper que o snapgroup não fez. O cleanup do Snapper pode
/// levar um deles com a tela aberta, e até dar o número a outro snapshot: só sai
/// o subvolume de `ids`, que nunca se repete, e o que já sumiu não é falha.
fn delete_foreign(g: &Group, ids: &[u64]) -> (usize, Result<()>) {
    let mut deleted = 0;
    for (m, &id) in g.members.iter().zip(ids) {
        let label = || format!("apagar {} #{}", m.config, m.snapshot.number);
        let path = match foreign_path(m) {
            Ok(path) => path,
            Err(e) => return (deleted, Err(e.context(label()))),
        };
        // `Ok(false)` só quando com certeza não é ele: sem conseguir ler, para.
        let still_there = || -> Result<bool> {
            Ok(btrfs::subvol_id_if_exists(&path).with_context(label)? == Some(id))
        };
        match still_there() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => return (deleted, Err(e)),
        }
        if let Err(e) = snapper::delete(&m.config, m.snapshot.number) {
            if matches!(still_there(), Ok(false)) {
                continue;
            }
            return (deleted, Err(e.context(label())));
        }
        deleted += 1;
    }
    (deleted, Ok(()))
}

/// Os itens com todos os tree ids lidos, e os ids. Um que falhe vai inteiro para
/// `skipped`: sem os ids não dá para saber se está em uso nem o que libera.
fn keep_readable<T>(
    items: Vec<T>,
    ids: impl Fn(&T) -> Result<Vec<u64>>,
    name: impl Fn(&T) -> String,
    skipped: &mut Vec<String>,
) -> (Vec<T>, SubvolIds) {
    let mut kept = Vec::new();
    let mut kept_ids = Vec::new();
    for item in items {
        let Ok(found) = ids(&item) else {
            skipped.push(name(&item));
            continue;
        };
        kept.push(item);
        kept_ids.push(found);
    }
    (kept, kept_ids)
}

/// O que o `space` recomenda apagar: a lixeira inteira, os órfãos com mais de
/// `OLD_DAYS` dias, os não fixos além dos `KEEP_NEWEST` mais novos de cada fila
/// (como na retenção, uma rajada do pacman não empurra os saves), os saves não
/// fixos com mais de `OLD_DAYS` dias, menos o último, e o que o snap-pac deixou
/// há mais de `OLD_DAYS` dias, se com certeza ele não roda mais. Fixos fora da lixeira,
/// Regret, avulsos do Snapper, os que o snap-pac marcou como importantes, órfãos sem data e o que está montado ficam.
/// Índices do plano: os grupos da lixeira, depois `groups`, depois `snapper`
/// (ver `Mode::Space`).
fn recommend(t: &SpaceTargets, now: i64) -> DeletePlan {
    let unused = |ids: &[u64]| !ids.iter().any(|id| t.mounted.contains(id));
    let oldest_kept = now - space_ui::OLD_DAYS * 86_400;
    let mut groups: Vec<usize> = (0..t.trashed.len()).filter(|&i| unused(&t.trashed_ids[i])).collect();
    let mut autos: Vec<usize> = (0..t.groups.len()).filter(|&i| group::is_auto(&t.groups[i])).collect();
    // O id é o instante do save: o mais novo primeiro, sem depender da lista.
    autos.sort_by_key(|&i| std::cmp::Reverse(t.groups[i].id));
    let (pacman, saves): (Vec<usize>, Vec<usize>) = autos.into_iter().partition(|&i| group::is_pacman(&t.groups[i]));
    let stale_save = |&(place, i): &(usize, usize)| {
        place >= space_ui::KEEP_NEWEST || (place > 0 && t.groups[i].id < oldest_kept)
    };
    let mut old: Vec<usize> = pacman
        .into_iter()
        .skip(space_ui::KEEP_NEWEST)
        .chain(saves.into_iter().enumerate().filter(stale_save).map(|(_, i)| i))
        .filter(|&i| unused(&t.group_ids[i]))
        .collect();
    old.sort_unstable();
    groups.extend(old.into_iter().map(|i| t.trashed.len() + i));
    // A data mais nova do par: um `post` recente segura os dois.
    let left_behind = |g: &Group| {
        g.members.iter().all(|m| orphan::snapper_epoch(&m.snapshot.date).is_some_and(|epoch| epoch < oldest_kept))
    };
    if !t.snap_pac_runs {
        let first = t.trashed.len() + t.groups.len();
        let old = (0..t.snapper.len()).filter(|&i| t.snap_pac[i] && !group::is_important(&t.snapper[i]) && left_behind(&t.snapper[i]) && unused(&t.snapper_ids[i]));
        groups.extend(old.map(|i| first + i));
    }
    let orphans = (0..t.orphans.len())
        .filter(|&i| t.orphans[i].backed_up.is_some_and(|epoch| epoch < oldest_kept) && unused(&t.orphan_ids[i]))
        .collect();
    DeletePlan { groups, orphans }
}

/// O que cada tipo do plano libera, cada um sobre os anteriores.
fn recommended_slices(t: &SpaceTargets, plan: &DeletePlan, freed: impl Fn(&[u64]) -> u64) -> Vec<Slice> {
    let split = plan.groups.partition_point(|&i| i < t.trashed.len());
    let (trashed, rest) = plan.groups.split_at(split);
    let first_snapper = t.trashed.len() + t.groups.len();
    let (autos, snapper) = rest.split_at(rest.partition_point(|&i| i < first_snapper));
    accumulate(
        [
            (Kind::Trash, trashed.iter().map(|&i| &t.trashed_ids[i]).collect()),
            (Kind::Orphan, plan.orphans.iter().map(|&i| &t.orphan_ids[i]).collect()),
            (Kind::Auto, autos.iter().map(|&i| &t.group_ids[i - t.trashed.len()]).collect()),
            (Kind::Snapper, snapper.iter().map(|&i| &t.snapper_ids[i - first_snapper]).collect()),
        ],
        freed,
    )
}

/// Os saves e os do pacman não fixos que `plan` deixa.
fn kept_autos(t: &SpaceTargets, plan: &DeletePlan) -> (usize, usize) {
    let kept = t.groups.iter().enumerate().filter(|(i, g)| group::is_auto(g) && !plan.groups.contains(&(t.trashed.len() + i)));
    let (pacman, saves): (Vec<_>, Vec<_>) = kept.partition(|(_, g)| group::is_pacman(g));
    (saves.len(), pacman.len())
}

/// Fixos fora da lixeira com mais de `OLD_DAYS` dias, e o que eles liberam a
/// mais depois do plano.
fn old_fixed(t: &SpaceTargets, plan: &DeletePlan, now: i64, freed: impl Fn(&[u64]) -> u64) -> (usize, u64) {
    let oldest_kept = now - space_ui::OLD_DAYS * 86_400;
    let old = t.groups.iter().zip(&t.group_ids).filter(|(g, _)| !group::is_auto(g) && g.id < oldest_kept);
    let old: Vec<&Vec<u64>> = old.map(|(_, ids)| ids).collect();
    let all: Vec<&Vec<u64>> = t.trashed_ids.iter().chain(&t.group_ids).chain(&t.snapper_ids).collect();
    let mut ids: Vec<u64> = plan.groups.iter().flat_map(|&i| all[i].iter().copied()).collect();
    ids.extend(plan.orphans.iter().flat_map(|&i| t.orphan_ids[i].iter().copied()));
    let before = freed(&ids);
    ids.extend(old.iter().copied().flatten());
    (old.len(), freed(&ids) - before)
}

/// O snapshot do Snapper como a lista o mostra: a pasta no nome, e quem o fez.
fn describe_foreign(g: &mut Group, snap_pac: bool) -> &'static str {
    let origin = if snap_pac { "snap-pac" } else { "Snapper" };
    let first = &mut g.members[0];
    let base = snapper::config_subvolume(&first.config).unwrap_or_else(|_| first.config.clone());
    first.snapshot.description = format!("{base}  {}", first.snapshot.description.trim());
    origin
}

/// Confirmação dos recomendados, ou lista → revisão, e apaga de vez.
fn space_clean(
    device: &str,
    toplevel: &Path,
    t: SpaceTargets,
    map: Option<space::SpaceMap>,
    next: space_ui::Next,
) -> Result<()> {
    let plan = recommend(&t, epoch_now()?);
    let trashed = t.trashed.len();
    let prune_days = config::load().trash_prune_days;
    let purge_due: Vec<delete_ui::PurgeDue> =
        t.trashed.iter().map(|g| crate::ui::trash::purge_due(g, prune_days)).collect();
    let mut groups: Vec<Group> = t.trashed.into_iter().chain(t.groups).collect();
    let mut kernel_labels = group::kernel_labels(&groups, toplevel);
    let mut origins = pacman_log::origin_labels(&groups);
    let mut kinds = vec![Kind::Trash; trashed];
    kinds.extend(groups[trashed..].iter().map(checkpoint_kind));
    let snapper = t.snapper.len();
    for (mut g, snap_pac) in t.snapper.into_iter().zip(t.snap_pac) {
        origins.insert(g.id, describe_foreign(&mut g, snap_pac).to_string());
        kernel_labels.insert(g.id, "—".to_string());
        kinds.push(Kind::Snapper);
        groups.push(g);
    }
    // Subvolume novo ou apagado desde a leitura: lê de novo, em segundo plano.
    let scan = map.is_none().then(|| {
        let device = PathBuf::from(device);
        std::thread::spawn(move || space::scan(&device))
    });
    let mut estimator = SpaceEstimator {
        scan,
        map: map.map(Ok),
        group_ids: t.trashed_ids.into_iter().chain(t.group_ids).chain(t.snapper_ids).collect(),
        orphan_ids: t.orphan_ids,
        kinds,
    };
    let ctx = DeleteContext {
        groups: &groups,
        kernel_labels: &kernel_labels,
        origins: &origins,
        orphans: &t.orphans,
        mode: delete_ui::Mode::Space { trashed, snapper },
        purge_due: &purge_due,
        recommended: Some(&plan),
    };
    let confirm = next == space_ui::Next::Recommended;
    let Some(chosen) = delete_ui::select_space_plan(&ctx, confirm, &mut |g, o| estimator.estimate(g, o))? else {
        snapshots::print_delete_cancelled();
        return Ok(());
    };
    let predicted = estimator.freed(&chosen.groups.iter().copied().collect(), &chosen.orphans.iter().copied().collect());

    let free_before = free_bytes(Path::new("/"));
    let progress = space_ui::Progress::start(chosen.groups.len() + chosen.orphans.len());
    let done = delete_chosen(
        &chosen,
        |i| {
            progress.step();
            delete_orphan(&t.orphans[i], toplevel)
        },
        |i| {
            progress.step();
            if estimator.kinds[i] == Kind::Snapper {
                return delete_foreign(&groups[i], &estimator.group_ids[i]);
            }
            delete_group_members(&groups[i])
        },
    );
    progress.finish();
    let count = |kind| done.groups.iter().filter(|&&i| estimator.kinds[i] == kind).count();
    space_ui::print_deleted(count(Kind::Trash), done.orphans.len(), count(Kind::Auto), count(Kind::Fixed), count(Kind::Snapper));
    if done.subvolumes > 0 {
        report_freed(free_before, predicted.filter(|_| done.error.is_none()), false);
    }
    done.error.map_or(Ok(()), Err)
}

/// O que `delete_chosen` apagou por inteiro, os subvolumes que saíram (também
/// os de um item que falhou no meio) e a falha que parou tudo.
#[derive(Default)]
struct Deleted {
    groups: Vec<usize>,
    orphans: Vec<usize>,
    subvolumes: usize,
    error: Option<anyhow::Error>,
}

/// Apaga só o que está em `plan`, um item por vez, e para na primeira falha: o
/// que ainda não saiu fica como estava. As funções recebem o índice do plano.
fn delete_chosen(
    plan: &DeletePlan,
    mut orphan: impl FnMut(usize) -> (usize, Result<()>),
    mut group: impl FnMut(usize) -> (usize, Result<()>),
) -> Deleted {
    let mut done = Deleted::default();
    for &i in &plan.orphans {
        let (n, result) = orphan(i);
        done.subvolumes += n;
        if let Err(e) = result {
            done.error = Some(e);
            return done;
        }
        done.orphans.push(i);
    }
    for &i in &plan.groups {
        let (n, result) = group(i);
        done.subvolumes += n;
        if let Err(e) = result {
            done.error = Some(e);
            return done;
        }
        done.groups.push(i);
    }
    done
}

fn delete_orphan(orphan: &OrphanBackup, toplevel: &Path) -> (usize, Result<()>) {
    let mut deleted = 0;
    for name in &orphan.subvols {
        if let Err(e) = btrfs::delete_subvolume_tree(toplevel, name) {
            return (deleted, Err(e.context(format!("apagar {name}"))));
        }
        deleted += 1;
    }
    (deleted, Ok(()))
}

/// Snapshots do Snapper e sobras de restore que não estão em `claimed`.
fn other_snapshots(subvols: &[(u64, String)], claimed: &HashSet<u64>) -> Vec<u64> {
    subvols
        .iter()
        .filter(|(id, path)| !claimed.contains(id) && is_snapshot_path(path))
        .map(|(id, _)| *id)
        .collect()
}

/// `…/.snapshots/<n>/snapshot` ou, no top-level, `<base>_snapg_…` e
/// `<base>_backup_…` (estes, os que as proteções tiraram dos órfãos).
fn is_snapshot_path(path: &str) -> bool {
    let mut parts = path.rsplit('/');
    if parts.next() == Some("snapshot")
        && parts.next().is_some_and(|n| n.parse::<u32>().is_ok())
        && parts.next().is_some_and(|dir| dir.ends_with("snapshots"))
    {
        return true;
    }
    !path.contains('/') && (path.contains("_snapg_") || path.contains("_backup_"))
}

/// `data` só conta o que um subvolume vivo alcança; o que `dying` subvolumes já
/// apagados ainda seguram aparece em `used`.
struct DiskUse {
    used: u64,
    data: u64,
    reserved: u64,
    dying: usize,
}

/// Cada tipo entra sobre os anteriores e vale o que ele acrescenta: o que dois
/// tipos dividem só entre si cai no segundo. O resto dos dados é o sistema; o
/// que não é dado nem livre são os metadados e, com subvolumes na fila do btrfs,
/// o que ele ainda vai devolver.
fn space_slices(t: &SpaceTargets, disk: &DiskUse, freed: impl Fn(&[u64]) -> u64) -> Vec<Slice> {
    let by_auto = |auto: bool| -> Vec<&Vec<u64>> {
        t.groups.iter().zip(&t.group_ids).filter(|(g, _)| group::is_auto(g) == auto).map(|(_, ids)| ids).collect()
    };
    let others: Vec<Vec<u64>> = t.others.iter().map(|&id| vec![id]).collect();
    let snapshots = accumulate(
        [
            (Kind::Trash, t.trashed_ids.iter().collect()),
            (Kind::Orphan, t.orphan_ids.iter().collect()),
            (Kind::Auto, by_auto(true)),
            // Antes dos fixos: o que os dois dividem só sai com os fixos.
            (Kind::Snapper, t.snapper_ids.iter().collect()),
            (Kind::Fixed, by_auto(false)),
            (Kind::Other, others.iter().collect()),
        ],
        freed,
    );
    let held: u64 = snapshots.iter().map(|s| s.bytes).sum();
    let mut slices = vec![Slice { kind: Kind::System, bytes: disk.data.saturating_sub(held), count: 0 }];
    slices.extend(snapshots);
    let rest = disk.used.saturating_sub(disk.data);
    let freeing = if disk.dying > 0 { rest.saturating_sub(disk.reserved) } else { 0 };
    slices.push(Slice { kind: Kind::Metadata, bytes: rest - freeing, count: 0 });
    if disk.dying > 0 {
        slices.push(Slice { kind: Kind::Freeing, bytes: freeing, count: disk.dying });
    }
    slices
}

/// Soma os tipos na ordem: cada fatia é o que o tipo libera a mais.
fn accumulate<const N: usize>(kinds: [(Kind, Vec<&Vec<u64>>); N], freed: impl Fn(&[u64]) -> u64) -> Vec<Slice> {
    let mut ids: Vec<u64> = Vec::new();
    let mut before = 0;
    let mut slices = Vec::new();
    for (kind, members) in kinds {
        ids.extend(members.iter().copied().flatten());
        let after = freed(&ids);
        slices.push(Slice { kind, bytes: after - before, count: members.len() });
        before = after;
    }
    slices
}

fn checkpoint_kind(g: &Group) -> Kind {
    if group::is_auto(g) { Kind::Auto } else { Kind::Fixed }
}

/// Tudo que `delete` e `trash` sabem apagar, com o que cada um libera sozinho.
fn space_items(t: &SpaceTargets, freed: impl Fn(&[u64]) -> u64) -> Vec<Item> {
    let day = |date: &str| date.chars().take(10).collect::<String>();
    let checkpoint = |g: &Group, ids: &[u64], kind| Item {
        kind,
        name: group::description(g).to_string(),
        date: day(group::date(g)),
        bytes: freed(ids),
    };
    let mut items: Vec<Item> = Vec::new();
    items.extend(t.groups.iter().zip(&t.group_ids).map(|(g, ids)| {
        checkpoint(g, ids, checkpoint_kind(g))
    }));
    items.extend(t.trashed.iter().zip(&t.trashed_ids).map(|(g, ids)| checkpoint(g, ids, Kind::Trash)));
    items.extend(t.snapper.iter().zip(&t.snapper_ids).map(|(g, ids)| checkpoint(g, ids, Kind::Snapper)));
    items.extend(t.orphans.iter().zip(&t.orphan_ids).map(|(o, ids)| Item {
        kind: Kind::Orphan,
        name: o.bases.join(" "),
        date: day(&o.created),
        bytes: freed(ids),
    }));
    items
}

/// Diagnóstico da estimativa exata (`snapg space-probe`): tempo da leitura dos
/// metadados e quanto sairia apagando todos os órfãos, todos os checkpoints ou
/// os dois. Só leitura.
pub fn space_probe() -> Result<()> {
    let device = btrfs::fs_device("/")?;
    let map = space::scan(Path::new(&device))?;
    let s = &map.stats;
    println!("dispositivo  {device}");
    println!(
        "leitura      {:.1} s ({:.1} s lendo blocos, {} tentativa(s))",
        s.elapsed.as_secs_f64(),
        s.reading.as_secs_f64(),
        s.attempts
    );
    println!("subvolumes   {} ({} sendo apagados pelo btrfs)", s.subvolumes, s.dead_subvolumes);
    println!("blocos       {} ({} de metadados)", s.blocks, gib(s.metadata_bytes));
    println!("extents      {} ({} de dados)", s.extents, gib(s.data_bytes));
    println!("conjuntos    {}", s.sets);

    let configs = snapper::list_configs()?;
    let uuid = btrfs::fs_uuid("/")?;
    let mount_path = rollback::toplevel_mount_path(&uuid);
    btrfs::mount_toplevel(&uuid, &mount_path).context("mount toplevel falhou")?;
    let result = probe_selections(&map, &configs, &mount_path);
    let _ = btrfs::umount_toplevel(&mount_path);
    result
}

fn probe_selections(map: &space::SpaceMap, configs: &[String], toplevel: &Path) -> Result<()> {
    let bases = config_base_subvols(configs)?;
    let mut orphan_ids = Vec::new();
    for orphan in orphan::find(toplevel, &bases)? {
        for name in &orphan.subvols {
            orphan_ids.push(btrfs::subvol_id(&toplevel.join(name))?);
        }
    }
    let mut checkpoint_ids = Vec::new();
    for g in group::list_groups()? {
        for m in &g.members {
            checkpoint_ids.push(btrfs::subvol_id(&rollback::member_snapshot_path(m, toplevel)?)?);
        }
    }
    let both: Vec<u64> = orphan_ids.iter().chain(&checkpoint_ids).copied().collect();

    println!();
    let started = std::time::Instant::now();
    for (label, ids) in [
        ("todos os órfãos", &orphan_ids),
        ("todos os checkpoints", &checkpoint_ids),
        ("órfãos + checkpoints", &both),
    ] {
        let freed = map.freed(ids);
        println!(
            "{label:<22} {:>3} subvolumes   dados {:>10}   metadados {:>10}",
            ids.len(),
            gib(freed.data),
            gib(freed.metadata)
        );
    }
    println!("cálculo das 3 seleções  {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
    Ok(())
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// `snapg boot-check`, no fim de uma transação que mexeu no boot: avisa antes
/// do reboot quando o Limine recusaria uma entrada. Nunca aborta: a transação
/// já aconteceu, e o aviso aponta o `doctor`.
pub fn boot_check() -> Result<()> {
    let report = crate::boot::check_after_transaction()?;
    crate::ui::pacman::print_boot_check(report.as_ref());
    Ok(())
}

/// Chamado pelo hook do pacman antes de transações que mexem em kernel ou
/// initramfs. Com uma restauração pendente, o kernel novo iria para o /boot
/// e os módulos para o root antigo; o reboot subiria o root restaurado com um
/// kernel que ele não tem. Falha de diagnóstico não bloqueia o pacman.
pub fn pending_check() -> Result<()> {
    if !pending_restore_swaps_root().unwrap_or(false) {
        return Ok(());
    }
    bail!(
        "há uma restauração do snapgroup aguardando reboot.\n  \
         Atualizar kernel/initramfs agora deixaria o /boot fora de sincronia com o root restaurado.\n  \
         Reinicie, ou rode 'snapg restore' para cancelar a restauração, e repita a transação."
    )
}

fn default_checkpoint_name(epoch: i64) -> String {
    match local_datetime_from_epoch(epoch) {
        Ok(date) => format!("Checkpoint {date}"),
        Err(_) => format!("Checkpoint {epoch}"),
    }
}

fn local_datetime_from_epoch(epoch: i64) -> Result<String> {
    date_format(&format!("@{epoch}"), "+%Y-%m-%d %H:%M")
}

fn origin_date_from_creation_time(creation_time: &str) -> Result<String> {
    date_format(creation_time, "+%Y-%m-%dT%H:%M:%S%z")
}

fn date_format(input: &str, fmt: &str) -> Result<String> {
    let out = std::process::Command::new("date")
        .args(["-d", input, fmt])
        .output()
        .context("date falhou")?;
    if !out.status.success() {
        bail!("date -d {input}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// /boot (FAT32) ficou dessincronizado do root restaurado. Bootar agora cai
/// em emergency mode (kernel não acha seus módulos). Bloqueia o reboot e
/// instrui a recuperação específica do caminho que falhou.
fn abort_reboot_boot_desync(restored_root: &Path, e: anyhow::Error, recovery: &str) -> Result<()> {
    doctor::handle_boot_sync_failure(restored_root, Path::new("/boot"), e, recovery)
}

fn finish_restore_with_undo(
    done: &[rollback::Done],
    mount_path: &Path,
) -> Result<()> {
    // Ctrl-C guardado durante o sync: o usuário quer sair. Sai como no
    // "reiniciar depois" (cleanup armado, restore pendente explicado), sem
    // abrir o menu.
    if crate::proc::signal_pending() {
        let later = reboot_later(done, mount_path);
        crate::proc::deliver_deferred_signal();
        return later;
    }
    match crate::ui::restore::select_post_restore_action()? {
        PostRestoreAction::Undo => undo_restore_before_reboot(done, mount_path),
        PostRestoreAction::RebootNow => {
            arm_cleanup_for_restore(done, mount_path)?;
            reboot_now()
        }
        PostRestoreAction::RebootLater => reboot_later(done, mount_path),
    }
}

/// "Reiniciar depois": o restore está aplicado e pendente de reboot. Com a
/// conferência barrando, a tela diz isso e que não é para reiniciar ainda.
fn reboot_later(done: &[rollback::Done], mount_path: &Path) -> Result<()> {
    arm_cleanup_for_restore(done, mount_path)?;
    if boot_blocks_reboot() {
        crate::ui::restore::print_restored_reboot_blocked();
        return Err(RebootBlocked.into());
    }
    crate::ui::restore::print_manual_reboot();
    Ok(())
}

fn undo_restore_before_reboot(
    done: &[rollback::Done],
    mount_path: &Path,
) -> Result<()> {
    let any_undo = done.iter().any(done_is_regret_undo);
    if any_undo && !done.iter().all(done_is_regret_undo) {
        bail!("pending misto entre undo de Regret e restore normal; abortando cancelamento");
    }

    // Uma janela só para o sync e a troca de subvolumes: um Ctrl-C adiado que
    // valesse no fim do sync mataria o snapg com o /boot já no kernel do
    // sistema que fica e o `@` ainda no restaurado. O sync abre a dele por
    // dentro; o sinal espera o ponto seguro. Sem /boot a reescrever (restore
    // só do /home, /boot no Btrfs), o escudo da troca basta.
    let root_member = done.iter().find(|d| d.mountpoint == "/");
    let _window = match root_member {
        Some(_) if boot::boot_is_fat32()? => Some(crate::proc::critical_window()),
        _ => None,
    };

    // Sincroniza o /boot com o sistema que vai permanecer ANTES do swap dos
    // subvols: o backup_subvol é o chão vivo, o mesmo conteúdo que ocupará o
    // nome ativo depois. Se o sync for interrompido (Ctrl-C), o pending ainda
    // existe e o gate FAT32 ressincroniza na próxima execução. Na ordem
    // inversa (swap primeiro), uma interrupção aqui deixava o /boot
    // dessincronizado já sem pending — invisível para o gate, só um doctor
    // explícito detectava.
    let cancel_boot_sync = if let Some(root) = root_member {
        let remaining_root = mount_path.join(&root.backup_subvol);
        boot::sync_fat32_before_cancel(&remaining_root)
            .context("sincronizar /boot com o sistema atual; nada foi desfeito")?
    } else {
        None
    };

    if any_undo {
        rollback::cancel_regret_undo(done, mount_path)
            .context("cancelar restauração de Regret antes do reboot")?;
    } else {
        rollback::revert_partial(done, mount_path).context("desfazer restauração antes do reboot")?;
    }
    if let Some(sync) = cancel_boot_sync {
        sync.finish_btrfs();
    }

    crate::ui::restore::print_restore_undone(done.len());
    Ok(())
}

fn arm_cleanup_for_restore(
    done: &[rollback::Done],
    mount_path: &Path,
) -> Result<()> {
    if !done.iter().any(done_needs_boot_cleanup) {
        return Ok(());
    }

    let cleanup_root = done
        .iter()
        .find(|d| d.mountpoint == "/")
        .map(|root| mount_path.join(&root.current_subvol));
    match arm_boot_cleanup(cleanup_root.as_deref().unwrap_or(Path::new("/"))) {
        Ok(()) => crate::ui::restore::print_cleanup_armed(),
        Err(e) => crate::ui::restore::print_cleanup_arm_failed(&e),
    }
    Ok(())
}

fn done_needs_boot_cleanup(done: &rollback::Done) -> bool {
    done.backup_subvol
        .starts_with(&rollback::discard_prefix(&done.current_subvol))
        || done
            .backup_subvol
            .starts_with(&rollback::undo_prefix(&done.current_subvol))
}

fn done_is_regret_undo(done: &rollback::Done) -> bool {
    done.backup_subvol
        .starts_with(&rollback::undo_prefix(&done.current_subvol))
}

/// Reboot barrado pela conferência: o motivo já está na tela, e o `main` só
/// sai com status 1 (um `snapg restore && reboot` não pode seguir em frente).
#[derive(Debug)]
pub struct RebootBlocked;

impl std::fmt::Display for RebootBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reboot barrado: o próximo boot falharia")
    }
}

impl std::error::Error for RebootBlocked {}

fn prompt_reboot() -> Result<()> {
    crate::proc::deliver_deferred_signal();
    if boot_blocks_reboot() {
        crate::ui::restore::print_restored_reboot_blocked();
        return Err(RebootBlocked.into());
    }
    if !crate::ui::restore::confirm_reboot_now()? {
        crate::ui::restore::print_manual_reboot();
        return Ok(());
    }
    reboot_unchecked()
}

fn reboot_now() -> Result<()> {
    crate::proc::deliver_deferred_signal();
    if boot_blocks_reboot() {
        crate::ui::restore::print_restored_reboot_blocked();
        return Err(RebootBlocked.into());
    }
    reboot_unchecked()
}

/// A conferência antes do reboot (`boot::check_before_reboot`): `true` quando
/// o próximo boot falharia, com o motivo já na tela; os avisos saem sem barrar.
/// Uma conferência que não consegue rodar também barra: reiniciar sem saber é
/// o que ela existe para evitar, e o usuário ainda pode reiniciar à mão.
pub(crate) fn boot_blocks_reboot() -> bool {
    match boot::check_before_reboot() {
        Ok(check) => {
            crate::ui::restore::print_reboot_check(&check);
            !check.blocks.is_empty()
        }
        Err(e) => {
            crate::ui::restore::print_reboot_check_failed(&e);
            true
        }
    }
}

fn reboot_unchecked() -> Result<()> {
    // -i ignora inhibitors (ex: sessão GNOME bloqueando reboot).
    // Sem isso, o reboot falha silenciosamente e o utilizador fica
    // rodando no subvolume antigo sem saber.
    let status = std::process::Command::new("systemctl")
        .args(["reboot", "-i"])
        .status()
        .context("invocar systemctl reboot -i")?;
    if !status.success() {
        bail!("systemctl reboot -i falhou com status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        dedup_trashed_regret_groups, duplicate_regret_groups, duplicate_regrets_matching,
        hide_checkpoint_for_active_regret, is_snapshot_path, other_snapshots, pending_current_subvol,
        space_items, space_slices, SpaceTargets, DiskUse, delete_chosen, keep_readable, recommend, recommended_slices, snapgroup_id_from_info_xml,
        snapgroup_userdata_value_from_info_xml, wait_with_limit, with_hidden_duplicates, xml_text,
    };
    use crate::group::{Group, Member};
    use crate::snapper::Snapshot;
    use crate::ui::restore::RegretInfo;
    use crate::ui::space::Kind;
    use serde_json::json;
    use std::collections::{BTreeSet, HashSet};

    fn space_group(id: i64, auto: &str) -> Group {
        let snapshot = Snapshot {
            number: id as u32,
            date: "2026-11-09 16:12:00".to_string(),
            description: format!("grupo {id}"),
            userdata: Some(json!({"snapgroup-id": id.to_string(), "snapgroup-auto": auto})),
            kind: "single".to_string(),
            user: "root".to_string(),
            cleanup: String::new(),
        };
        Group { id, members: vec![Member { config: "root".to_string(), snapshot }] }
    }

    #[test]
    fn space_rows_add_up_to_the_disk_and_count_shared_data_once() {
        let targets = SpaceTargets {
            trashed: vec![space_group(1, "1")],
            trashed_ids: vec![vec![1]],
            groups: vec![space_group(2, "1"), space_group(3, "0")],
            group_ids: vec![vec![2], vec![3]],
            orphans: Vec::new(),
            orphan_ids: Vec::new(),
            snapper: vec![space_group(-1, "0")],
            snapper_ids: vec![vec![5]],
            snap_pac: vec![false],
            snap_pac_runs: false,
            others: vec![4],
            mounted: HashSet::new(),
            all: BTreeSet::new(),
            skipped: Vec::new(),
        };
        // Extents: (quem os alcança, bytes). O sistema atual é o 9.
        let extents: [(&[u64], u64); 8] =
            [(&[1], 10), (&[1, 2], 7), (&[2, 3], 20), (&[3], 5), (&[5], 1), (&[3, 5], 4), (&[4, 5], 2), (&[3, 9], 50)];
        let freed = |ids: &[u64]| -> u64 {
            extents.iter().filter(|(owners, _)| owners.iter().all(|o| ids.contains(o))).map(|(_, b)| b).sum()
        };
        let mut disk = DiskUse { used: 109, data: 99, reserved: 10, dying: 0 };
        let slices = space_slices(&targets, &disk, freed);
        let got: Vec<(Kind, u64, usize)> = slices.iter().map(|s| (s.kind, s.bytes, s.count)).collect();
        assert_eq!(
            got,
            [
                (Kind::System, 50, 0),
                (Kind::Trash, 10, 1),
                (Kind::Orphan, 0, 0),
                (Kind::Auto, 7, 1),
                (Kind::Snapper, 1, 1),
                (Kind::Fixed, 29, 1),
                (Kind::Other, 2, 1),
                (Kind::Metadata, 10, 0),
            ]
        );
        assert_eq!(slices.iter().map(|s| s.bytes).sum::<u64>(), 109);

        // Apagados que o btrfs ainda segura: fora dos metadados, e a soma fecha.
        disk.used = 139;
        disk.dying = 4;
        let slices = space_slices(&targets, &disk, freed);
        let tail: Vec<(Kind, u64, usize)> = slices[7..].iter().map(|s| (s.kind, s.bytes, s.count)).collect();
        assert_eq!(tail, [(Kind::Metadata, 10, 0), (Kind::Freeing, 30, 4)]);
        assert_eq!(slices.iter().map(|s| s.bytes).sum::<u64>(), 139);

        let items: Vec<(Kind, u64)> = space_items(&targets, freed).iter().map(|i| (i.kind, i.bytes)).collect();
        assert_eq!(items, [(Kind::Auto, 0), (Kind::Fixed, 5), (Kind::Trash, 10), (Kind::Snapper, 1)]);
    }

    fn old_orphan(backed_up: Option<i64>) -> crate::orphan::OrphanBackup {
        crate::orphan::OrphanBackup {
            label: "x".to_string(),
            subvols: vec!["@_backup_x".to_string()],
            bases: vec!["@".to_string()],
            created: String::new(),
            backed_up,
        }
    }

    /// Base dos ids (o instante do save) dos vivos: 10 dias antes do dia 100.
    const RECENT: i64 = 90 * 86_400;

    /// Lixeira 1 e 2; vivos do mais novo ao mais antigo, com um fixo no meio.
    fn cleanable() -> SpaceTargets {
        let day = 86_400;
        let groups: Vec<Group> =
            (0..9).map(|n| space_group(RECENT + 100 - n, if n == 6 { "0" } else { "1" })).collect();
        SpaceTargets {
            trashed: vec![space_group(1, "0"), space_group(2, "1")],
            trashed_ids: vec![vec![1], vec![2]],
            group_ids: groups.iter().map(|g| vec![(g.id - RECENT) as u64]).collect(),
            groups,
            orphans: vec![old_orphan(Some(9 * day)), old_orphan(Some(80 * day)), old_orphan(None)],
            orphan_ids: vec![vec![21], vec![22], vec![23]],
            snapper: Vec::new(),
            snapper_ids: Vec::new(),
            snap_pac: Vec::new(),
            snap_pac_runs: false,
            others: vec![30],
            mounted: HashSet::new(),
            all: BTreeSet::new(),
            skipped: Vec::new(),
        }
    }

    #[test]
    fn recommends_trash_old_orphans_and_autos_beyond_the_newest() {
        let now = 100 * 86_400;
        let targets = cleanable();
        let plan = recommend(&targets, now);
        // 2 da lixeira; dos vivos, 0..=4 são os 5 não fixos mais novos e o 6 é fixo.
        assert_eq!(plan.groups, [0, 1, 2 + 5, 2 + 7, 2 + 8]);
        assert_eq!(plan.orphans, [0]);
        let counts: Vec<(Kind, u64, usize)> = recommended_slices(&targets, &plan, |ids| ids.len() as u64)
            .iter()
            .map(|s| (s.kind, s.bytes, s.count))
            .collect();
        assert_eq!(counts, [(Kind::Trash, 2, 2), (Kind::Orphan, 1, 1), (Kind::Auto, 3, 3), (Kind::Snapper, 0, 0)]);
    }

    #[test]
    fn pacman_checkpoints_do_not_push_the_saves_out() {
        let mut targets = cleanable();
        // Os 6 mais novos são do pacman; os 3 seguintes, do save (um fixo).
        for g in &mut targets.groups[..6] {
            let userdata = g.members[0].snapshot.userdata.as_mut().unwrap();
            userdata["snapgroup-trigger"] = json!("pacman");
        }
        let plan = recommend(&targets, 100 * 86_400);
        assert_eq!(plan.groups, [0, 1, 2 + 5]);
    }

    #[test]
    fn old_saves_leave_except_the_last_one() {
        let mut targets = cleanable();
        for g in &mut targets.groups {
            g.id -= 40 * 86_400;
        }
        let now = 100 * 86_400;
        let plan = recommend(&targets, now);
        // Todos com 50 dias: fica o save mais novo (0) e o fixo (6).
        assert_eq!(plan.groups, [0, 1, 3, 4, 5, 6, 7, 9, 10]);
        assert_eq!(super::kept_autos(&targets, &plan), (1, 0));
        // O fixo antigo só é contado, com o que sairia além do plano.
        assert_eq!(super::old_fixed(&targets, &plan, now, |ids| ids.len() as u64), (1, 1));
        // Do pacman, a idade não conta: ficam os 5 mais novos.
        for g in &mut targets.groups {
            g.members[0].snapshot.userdata.as_mut().unwrap()["snapgroup-trigger"] = json!("pacman");
        }
        assert_eq!(recommend(&targets, now).groups, [0, 1, 2 + 5, 2 + 7, 2 + 8]);
    }

    /// O caminho real do Snapper, num btrfs descartável. Precisa de uma config só,
    /// apontando para ele, que o `snapper` do PATH enxergue. Sem as variáveis não
    /// roda, e recusa qualquer outra config.
    #[test]
    #[ignore = "precisa de root, SNAPG_TEST_BTRFS e SNAPG_TEST_SNAPPER (a única config do Snapper)"]
    fn foreign_items_leave_for_real_and_a_vanished_one_does_not_stop() {
        use std::path::Path;
        let (Ok(top), Ok(config)) = (std::env::var("SNAPG_TEST_BTRFS"), std::env::var("SNAPG_TEST_SNAPPER")) else {
            eprintln!("sem SNAPG_TEST_SNAPPER: não rodou");
            return;
        };
        assert_eq!(crate::snapper::list_configs().unwrap(), std::slice::from_ref(&config));
        assert_eq!(crate::snapper::config_subvolume(&config).unwrap(), top);
        let run = |args: &[&str]| {
            let out = std::process::Command::new("snapper").args(["-c", &config]).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let pair = || {
            let pre = run(&["create", "-t", "pre", "-c", "number", "-p"]);
            let post = run(&["create", "-t", "post", "--pre-number", &pre, "-c", "number", "-p"]);
            [pre, post]
        };
        let (gone, kept) = (pair(), pair());
        let foreign = crate::group::list_everything().unwrap().foreign;
        assert_eq!(foreign.len(), 2);
        let of = |pair: &[String; 2]| {
            let number = pair[0].parse::<u32>().unwrap();
            foreign.iter().find(|g| g.members[0].snapshot.number == number).unwrap()
        };
        let ids = |g: &Group| super::foreign_subvol_ids(g).unwrap();
        let (gone_group, kept_group) = (of(&gone), of(&kept));
        assert_eq!((gone_group.members.len(), kept_group.members.len()), (2, 2));
        let (gone_ids, kept_ids) = (ids(gone_group), ids(kept_group));

        // Outro disco: não entra no `space` de `/`.
        assert_ne!(crate::btrfs::fs_id(Path::new(&top)).unwrap(), crate::btrfs::fs_id(Path::new("/")).unwrap());
        assert!(super::on_the_root_disk(crate::group::list_everything().unwrap().foreign).unwrap().is_empty());

        // O cleanup levou o `pre`: o `post` sai, sem erro.
        run(&["delete", &gone[0]]);
        let (deleted, result) = super::delete_foreign(gone_group, &gone_ids);
        assert!(result.is_ok() && deleted == 1, "{deleted} {result:?}");
        // Número de outro subvolume: não é tocado.
        let (deleted, result) = super::delete_foreign(kept_group, &[u64::MAX, u64::MAX]);
        assert!(result.is_ok() && deleted == 0);
        assert_eq!(crate::group::list_everything().unwrap().foreign.len(), 1);
        let (deleted, result) = super::delete_foreign(kept_group, &kept_ids);
        assert!(result.is_ok() && deleted == 2, "{deleted} {result:?}");
        assert!(crate::group::list_everything().unwrap().foreign.is_empty());
        assert_eq!(super::delete_foreign(kept_group, &kept_ids).0, 0);
    }

    #[test]
    fn mounted_snapper_items_are_not_offered() {
        let items = vec![space_group(-1, "0"), space_group(-2, "0")];
        let (kept, ids) = super::drop_mounted(items, vec![vec![40, 41], vec![42]], &HashSet::from([41]));
        assert_eq!((kept.len(), kept[0].id, ids), (1, -2, vec![vec![42]]));
    }

    #[test]
    fn only_old_snap_pac_leftovers_are_recommended() {
        let foreign = |kinds: &[&str], cleanup: &str, date: &str| {
            let members = kinds.iter().map(|kind| {
                let mut member = space_group(1, "0").members.remove(0);
                member.snapshot.kind = kind.to_string();
                member.snapshot.cleanup = cleanup.to_string();
                member.snapshot.date = date.to_string();
                member.snapshot.userdata = None;
                member
            });
            Group { id: -1, members: members.collect() }
        };
        let mut targets = cleanable();
        targets.snapper = vec![
            foreign(&["pre", "post"], "number", "1970-01-10 10:00:00"),
            foreign(&["pre", "post"], "number", "1970-04-05 10:00:00"), // recente
            foreign(&["single"], "", "1970-01-10 10:00:00"),            // avulso
            foreign(&["pre", "post"], "number", "1970-01-10 10:00:00"), // fora do log
            foreign(&["pre"], "number", "sem data"),
            foreign(&["pre"], "number", "1970-01-10 10:00:00"), // montado
        ];
        targets.snapper_ids = (40..46).map(|id| vec![id]).collect();
        targets.snap_pac = vec![true, true, false, false, true, true];
        targets.mounted = HashSet::from([45]);
        let now = 100 * 86_400;
        let plan = recommend(&targets, now);
        assert_eq!(plan.groups[5..], [2 + 9]);
        let slices = recommended_slices(&targets, &plan, |ids| ids.len() as u64);
        assert_eq!((slices[3].kind, slices[3].count), (Kind::Snapper, 1));
        // Só o `post` marcado já segura o par.
        targets.snapper[0].members[1].snapshot.userdata = Some(json!({"important": "yes"}));
        assert_eq!(recommend(&targets, now).groups.len(), 5);
        targets.snapper[0].members[1].snapshot.userdata = None;
        targets.snap_pac_runs = true;
        assert_eq!(recommend(&targets, now).groups.len(), 5);
    }

    #[test]
    fn unreadable_items_leave_whole_and_are_named() {
        let mut skipped = Vec::new();
        let ids = |n: &u64| if *n == 2 { Err(anyhow::anyhow!("sumiu")) } else { Ok(vec![*n * 10]) };
        let (kept, kept_ids) = keep_readable(vec![1, 2, 3], ids, |n| format!("grupo {n}"), &mut skipped);
        assert_eq!((kept, kept_ids), (vec![1, 3], vec![vec![10], vec![30]]));
        assert_eq!(skipped, ["grupo 2"]);
    }

    #[test]
    fn mounted_snapshots_are_never_recommended() {
        let mut targets = cleanable();
        targets.mounted = HashSet::from([2, 21, 93]);
        let plan = recommend(&targets, 100 * 86_400);
        assert_eq!(plan.groups, [0, 2 + 5, 2 + 8]);
        assert!(plan.orphans.is_empty());
    }

    #[test]
    fn recommendation_does_not_depend_on_the_list_order() {
        let mut targets = cleanable();
        targets.groups.reverse();
        targets.group_ids.reverse();
        let plan = recommend(&targets, 100 * 86_400);
        let ids: Vec<i64> = plan.groups[2..].iter().map(|&i| targets.groups[i - 2].id - RECENT).collect();
        assert_eq!(ids, [92, 93, 95]);
    }

    #[test]
    fn deletes_only_what_was_chosen_and_stops_at_the_first_failure() {
        let plan = super::DeletePlan { groups: vec![1, 4, 6], orphans: vec![2] };
        let run = |fails: usize| {
            let calls = std::cell::RefCell::new(Vec::new());
            let done = delete_chosen(
                &plan,
                |i| {
                    calls.borrow_mut().push(("orphan", i));
                    (2, Ok(()))
                },
                |i| {
                    calls.borrow_mut().push(("group", i));
                    if i == fails { (1, Err(anyhow::anyhow!("falhou"))) } else { (3, Ok(())) }
                },
            );
            (done, calls.into_inner())
        };
        let (done, calls) = run(usize::MAX);
        assert_eq!(calls, [("orphan", 2), ("group", 1), ("group", 4), ("group", 6)]);
        assert_eq!((done.orphans, done.groups, done.subvolumes), (vec![2], vec![1, 4, 6], 11));
        assert!(done.error.is_none());

        let (done, calls) = run(4);
        assert_eq!(calls, [("orphan", 2), ("group", 1), ("group", 4)]);
        assert_eq!((done.groups, done.subvolumes), (vec![1], 6));
        assert!(done.error.is_some());
    }

    #[test]
    fn other_snapshots_skip_the_live_system_and_the_claimed() {
        assert!(is_snapshot_path("@/.snapshots/12/snapshot"));
        assert!(is_snapshot_path("@snapshots/12/snapshot"));
        assert!(is_snapshot_path("@home_snapg_regret"));
        assert!(is_snapshot_path("@_backup_2026-04-26_20:58:44"));
        assert!(!is_snapshot_path("@"));
        assert!(!is_snapshot_path("@/.snapshots"));
        assert!(!is_snapshot_path("@/var/lib/machines"));
        assert!(!is_snapshot_path("@home/projeto_backup_x/dados"));

        let subvols: Vec<(u64, String)> = [(1, "@"), (2, "@/.snapshots/1/snapshot"), (3, "@/.snapshots/2/snapshot")]
            .map(|(id, path)| (id, path.to_string()))
            .to_vec();
        assert_eq!(other_snapshots(&subvols, &HashSet::from([2])), [3]);
    }

    #[test]
    fn detects_pending_current_from_live_subvol_names() {
        assert_eq!(
            pending_current_subvol("@_snapg_regret").as_deref(),
            Some("@")
        );
        assert_eq!(
            pending_current_subvol("@home_snapg_discard_20260609-120000").as_deref(),
            Some("@home")
        );
        assert_eq!(
            pending_current_subvol("@root_snapg_undo_20260609-120000").as_deref(),
            Some("@root")
        );
        assert_eq!(pending_current_subvol("@home"), None);
        assert_eq!(pending_current_subvol("_snapg_regret"), None);
        assert_eq!(pending_current_subvol("@home_snapg_discard_"), None);
        assert_eq!(pending_current_subvol("@root_snapg_undo_"), None);
    }

    #[test]
    fn extracts_snapgroup_id_from_key_value_userdata() {
        let xml = r#"
            <snapshot>
              <userdata>
                <key>snapgroup-id</key>
                <value>1790000000</value>
              </userdata>
            </snapshot>
        "#;

        assert_eq!(
            snapgroup_id_from_info_xml(xml).as_deref(),
            Some("1790000000")
        );
    }

    #[test]
    fn extracts_snapgroup_id_from_equals_userdata() {
        let xml = r#"<userdata>snapgroup-id=1790000001</userdata>"#;

        assert_eq!(
            snapgroup_id_from_info_xml(xml).as_deref(),
            Some("1790000001")
        );
    }

    #[test]
    fn extracts_snapgroup_id_from_matching_userdata_block() {
        let xml = r#"
            <snapshot>
              <userdata>
                <key>numeric-other</key>
                <value>111</value>
              </userdata>
              <userdata>
                <key>snapgroup-id</key>
                <value>1790000002</value>
              </userdata>
            </snapshot>
        "#;

        assert_eq!(
            snapgroup_id_from_info_xml(xml).as_deref(),
            Some("1790000002")
        );
    }

    #[test]
    fn rejects_non_numeric_snapgroup_id_value() {
        let xml = r#"
            <userdata>
              <key>snapgroup-id</key>
              <value>179x</value>
            </userdata>
        "#;

        assert_eq!(snapgroup_id_from_info_xml(xml), None);
    }

    #[test]
    fn extracts_snapgroup_id_with_whitespace_and_newlines() {
        // xml_text faz trim do conteúdo interno, então key/value indentados em
        // múltiplas linhas ainda casam. Guarda de regressão dessa tolerância.
        let xml = r#"
            <userdata>
              <key>
                snapgroup-id
              </key>
              <value>
                1790000003
              </value>
            </userdata>
        "#;

        assert_eq!(
            snapgroup_id_from_info_xml(xml).as_deref(),
            Some("1790000003")
        );
    }

    #[test]
    fn extracts_regret_origin_date_from_userdata_block() {
        let xml = r#"
            <snapshot>
              <userdata>
                <key>snapgroup-origin-date</key>
                <value>2026-06-17T14:34:12-0400</value>
              </userdata>
            </snapshot>
        "#;

        assert_eq!(
            snapgroup_userdata_value_from_info_xml(xml, "snapgroup-origin-date").as_deref(),
            Some("2026-06-17T14:34:12-0400")
        );
    }

    #[test]
    fn hides_checkpoint_that_matches_active_regret_origin() {
        let saved_regret = regret_group(2, "2026-06-17T14:34:12-0400");
        let other = normal_group(1);
        let groups = vec![saved_regret, other];
        let mut regret = RegretInfo {
            entries: Vec::new(),
            creation_time: "2026-06-17 14:34:12 -0400".to_string(),
            origin_date: Some("2026-06-17T14:34:12-0400".to_string()),
            saved: false,
        };

        let visible = hide_checkpoint_for_active_regret(&groups, Some(&mut regret));

        assert!(regret.saved);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, 1);
    }

    #[test]
    fn dedups_trashed_regrets_by_origin_date() {
        let groups = vec![
            regret_group(3, "2026-06-17T14:34:12-0400"),
            regret_group(2, "2026-06-17T14:34:12-0400"),
            regret_group(1, "2026-06-16T21:15:00-0400"),
            normal_group(9),
        ];

        let visible = dedup_trashed_regret_groups(&groups);
        let ids: Vec<_> = visible.iter().map(|g| g.id).collect();

        assert_eq!(ids, vec![3, 1, 9]);
    }

    #[test]
    fn finds_duplicate_regrets_for_physical_purge() {
        let groups = vec![
            regret_group(3, "2026-06-17T14:34:12-0400"),
            regret_group(2, "2026-06-17T14:34:12-0400"),
            regret_group(1, "2026-06-16T21:15:00-0400"),
            normal_group(9),
        ];

        let duplicates = duplicate_regret_groups(&groups);
        let ids: Vec<_> = duplicates.iter().map(|g| g.id).collect();

        assert_eq!(ids, vec![2]);
    }

    #[test]
    fn duplicate_regret_match_excludes_keep_group() {
        let groups = vec![
            regret_group(3, "2026-06-17T14:34:12-0400"),
            regret_group(2, "2026-06-17T14:34:12-0400"),
            regret_group(1, "2026-06-16T21:15:00-0400"),
        ];

        let duplicates =
            duplicate_regrets_matching(&groups, groups[0].id, "2026-06-17T14:34:12-0400");
        let ids: Vec<_> = duplicates.iter().map(|g| g.id).collect();

        assert_eq!(ids, vec![2]);
    }

    #[test]
    fn visible_regret_carries_hidden_copies_for_the_estimate() {
        let all = vec![
            regret_group(3, "2026-06-17T14:34:12-0400"),
            regret_group(2, "2026-06-17T14:34:12-0400"),
            regret_group(1, "2026-06-16T21:15:00-0400"),
            normal_group(9),
        ];
        let visible = dedup_trashed_regret_groups(&all);

        let estimated = with_hidden_duplicates(&visible, &all);
        let members: Vec<Vec<u32>> =
            estimated.iter().map(|g| g.members.iter().map(|m| m.snapshot.number).collect()).collect();

        assert_eq!(estimated.iter().map(|g| g.id).collect::<Vec<_>>(), vec![3, 1, 9]);
        assert_eq!(members[0], vec![3, 2]);
        assert_eq!(members[1], vec![1]);
    }

    #[test]
    fn wait_with_limit_reports_the_exit_status() {
        let limit = std::time::Duration::from_secs(5);
        assert!(wait_with_limit(std::process::Command::new("true"), limit));
        assert!(!wait_with_limit(std::process::Command::new("false"), limit));
        assert!(!wait_with_limit(std::process::Command::new("/nonexistent/command"), limit));
    }

    #[test]
    fn wait_with_limit_kills_the_command_at_the_limit() {
        let mut sleep = std::process::Command::new("sleep");
        sleep.arg("30");
        let start = std::time::Instant::now();
        assert!(!wait_with_limit(sleep, std::time::Duration::from_millis(300)));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn reads_and_unescapes_xml_text() {
        let xml = r#"<description>root &amp; boot &lt;ok&gt;</description>"#;

        assert_eq!(
            xml_text(xml, "description").as_deref(),
            Some("root & boot <ok>")
        );
    }

    fn regret_group(id: i64, origin_date: &str) -> Group {
        let mut userdata = serde_json::Map::new();
        userdata.insert(
            "snapgroup-id".to_string(),
            serde_json::Value::String(id.to_string()),
        );
        userdata.insert(
            "snapgroup-origin".to_string(),
            serde_json::Value::String("regret".to_string()),
        );
        userdata.insert(
            "snapgroup-origin-date".to_string(),
            serde_json::Value::String(origin_date.to_string()),
        );

        Group {
            id,
            members: vec![Member {
                config: "root".to_string(),
                snapshot: Snapshot {
                    number: id as u32,
                    kind: "single".to_string(),
                    date: "2026-06-17 15:10:00".to_string(),
                    user: "root".to_string(),
                    description: "Regret 2026-06-17 14:34".to_string(),
                    cleanup: String::new(),
                    userdata: Some(serde_json::Value::Object(userdata)),
                },
            }],
        }
    }

    fn normal_group(id: i64) -> Group {
        Group {
            id,
            members: vec![Member {
                config: "root".to_string(),
                snapshot: Snapshot {
                    number: id as u32,
                    kind: "single".to_string(),
                    date: "2026-06-16 10:00:00".to_string(),
                    user: "root".to_string(),
                    description: "Checkpoint 2026-06-16 10:00".to_string(),
                    cleanup: String::new(),
                    userdata: Some(json!({ "snapgroup-id": id.to_string() })),
                },
            }],
        }
    }
}
