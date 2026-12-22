use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// True se /boot está montado em FAT32 (vfat).
pub fn is_fat32() -> bool {
    is_fat32_path(Path::new("/boot"))
}

pub fn is_fat32_path(boot: &Path) -> bool {
    boot_fstype(boot)
        .map(|fstype| fstype.eq_ignore_ascii_case("vfat"))
        .unwrap_or(false)
}

pub fn boot_fstype(boot: &Path) -> Result<String> {
    crate::proc::command("findmnt")
        .args(["-no", "FSTYPE", "--target"])
        .arg(boot)
        .output()
        .context("findmnt falhou")
        .and_then(|out| {
            if !out.status.success() {
                bail!(
                    "findmnt FSTYPE {}: {}",
                    boot.display(),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let fstype = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if fstype.is_empty() {
                bail!("FSTYPE vazio para {}", boot.display());
            }
            Ok(fstype)
        })
}

/// Sincroniza kernel e initramfs em /boot (FAT32) com o subvolume restaurado.
///
/// Para cada kernel ativo em /boot:
///   - localiza /usr/lib/modules/<kver>/ no snapshot cujo `pkgbase` casa
///   - copia o vmlinuz daquele kver para /boot
///   - regenera o initramfs com `mkinitcpio -k <kver> -r <restored_root>`
///
/// No final, recalcula hashes BLAKE2B em /boot/limine.conf. Sempre roda
/// quando /boot é FAT32 — o running kernel reportado por `uname -r` é só
/// o que carregou no boot atual, não reflete o estado escrito em /boot
/// (um `pacman -Syu` sem reboot deixa kernel novo no FAT32 e antigo
/// rodando; pular sync nesse caso quebra o boot seguinte).
const LIMINE_MUTEX_LIB: &str = "/usr/lib/limine/limine-mutex";
/// O `BOOT_PARTITION_LOCK` do `limine-mutex` (limine-snapper-sync 1.32): o
/// `/tmp/limine-global.lock` de antes não é mais usado por ninguém.
const LIMINE_LOCK_PATH: &str = "/run/lock/boot-partition.lock";

/// Adquire o mutex global do ecossistema limine antes de escrever em /boot.
///
/// Os pacman hooks, o limine-entry-tool e os scripts de mkinitcpio serializam
/// escritas no /boot com `flock` em /run/lock/boot-partition.lock (timeout de 30s).
/// O lock próprio do snapg só serializa instâncias do snapg; sem este, snapg e
/// um hook de pacman podiam escrever no /boot ao mesmo tempo. `Ok(None)`
/// quando o limine não está instalado — não cria lixo em /tmp.
fn lock_limine_mutex() -> Result<Option<fs::File>> {
    if !Path::new(LIMINE_MUTEX_LIB).exists() {
        return Ok(None);
    }
    // Sem truncate: o arquivo é compartilhado com o tooling do limine e o
    // lock é no inode, não no conteúdo.
    fs::create_dir_all("/run/lock").context("criar /run/lock")?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(LIMINE_LOCK_PATH)
        .with_context(|| format!("abrir {LIMINE_LOCK_PATH}"))?;

    use std::os::fd::AsRawFd;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(file));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(err).with_context(|| format!("flock {LIMINE_LOCK_PATH}"));
        }
        if std::time::Instant::now() >= deadline {
            return Err(LimineBusy.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// O mutex do limine não saiu em 30 s. Tipo próprio para quem chama dizer o
/// que ficou sem fazer (o sync, a conferência do boot).
#[derive(Debug)]
struct LimineBusy;

impl std::fmt::Display for LimineBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "outro processo segura o lock do limine ({LIMINE_LOCK_PATH}) há mais de 30s \
             (pacman/mkinitcpio em andamento?). Aguarde ele terminar e tente de novo."
        )
    }
}

impl std::error::Error for LimineBusy {}

/// Uma UKI empacota kernel + initramfs + cmdline num único `.efi`. O sync só
/// sabe copiar o vmlinuz e regenerar o initramfs; aplicado a uma UKI, trocaria
/// a imagem inteira por um kernel sem initramfs — e o verify ainda passaria.
///
/// Dois sinais, qualquer um basta:
/// - um `.efi` entre os alvos de vmlinuz — seria sobrescrito pelo sync;
/// - um `.efi` em `EFI/Linux` ou referenciado no limine.conf que seja de fato
///   uma UKI (PE com seção `.linux`), tenha o nome que tiver. Sem isto, uma
///   UKI fora do padrão de nome do scan (`arch-linux.efi`, `<id>-<kver>.efi`,
///   chainload `protocol: efi`) passava pelo preflight e o sync atualizava
///   arquivos que o firmware nunca boota.
fn find_uki(boot: &Path, groups: &[KernelGroup]) -> Option<PathBuf> {
    let target = groups.iter().flat_map(|g| &g.vmlinuz_paths).find(|p| has_efi_ext(p));
    if let Some(target) = target {
        return Some(target.clone());
    }
    uki_candidates(boot).into_iter().find(|p| is_uki(p))
}

fn has_efi_ext(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("efi"))
}

/// Imagens EFI que podem ser uma UKI: tudo em `EFI/Linux` e todo `.efi` que o
/// limine.conf referencia, em qualquer protocolo.
fn uki_candidates(boot: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(boot.join("EFI/Linux")) {
        candidates.extend(entries.flatten().map(|e| e.path()));
    }
    if let Ok(conf) = fs::read_to_string(limine_conf_path(boot)) {
        candidates.extend(conf.lines().filter_map(|l| limine_boot_path_from_line(boot, l)));
    }
    candidates.retain(|p| has_efi_ext(p) && p.is_file());
    candidates
}

fn is_uki(path: &Path) -> bool {
    use std::io::Read;
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    // Cabeçalhos e tabela de seções ficam no começo do arquivo.
    let mut head = Vec::new();
    if file.take(64 * 1024).read_to_end(&mut head).is_err() {
        return false;
    }
    pe_has_section(&head, b".linux")
}

/// True se `data` começa com um executável PE que tem a seção `name`. É a
/// seção `.linux` (o kernel embutido) que distingue uma UKI de qualquer outro
/// binário EFI, como o bootloader do Windows.
fn pe_has_section(data: &[u8], name: &[u8]) -> bool {
    let u16_at = |at: usize| {
        data.get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
    };
    if data.get(..2) != Some(b"MZ".as_slice()) {
        return false;
    }
    let Some(pe) = data
        .get(0x3c..0x40)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    else {
        return false;
    };
    if data.get(pe..pe + 4) != Some(b"PE\0\0".as_slice()) {
        return false;
    }
    let (Some(sections), Some(optional_header)) = (u16_at(pe + 6), u16_at(pe + 20)) else {
        return false;
    };
    let table = pe + 24 + optional_header;
    (0..sections).any(|i| {
        data.get(table + i * 40..table + i * 40 + 8)
            .is_some_and(|raw| raw.split(|b| *b == 0).next() == Some(name))
    })
}

fn uki_unsupported(uki: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "/boot usa UKI ({}), que o snapg ainda não sabe regenerar.\n  \
         Nada foi alterado em /boot.",
        uki.display()
    )
}

/// Preflight dos restores que trocam o root: recusa ANTES do rollback quando o
/// sync de /boot que viria depois não é suportado. Recusar só no sync deixaria
/// uma restauração pendente que não dá para concluir nem cancelar (o cancel
/// também sincroniza o /boot). /boot não-FAT32 → `Ok` (nada a sincronizar).
pub fn ensure_fat32_sync_supported() -> Result<()> {
    let boot = Path::new("/boot");
    if !is_fat32_path(boot) {
        return Ok(());
    }
    let groups = discover_kernel_groups(boot)?;
    match find_uki(boot, &groups) {
        Some(uki) => Err(uki_unsupported(&uki)),
        None => Ok(()),
    }
}

pub fn sync_fat32_paths(restored_root: &Path, boot: &Path) -> Result<()> {
    let mut panel = crate::ui::boot_sync::BootSyncPanel::new();
    sync_fat32_paths_with_panel(restored_root, boot, &mut panel)
}

pub(crate) fn sync_fat32_after_restore(restored_root: &Path) -> Result<()> {
    let mut panel = crate::ui::boot_sync::BootSyncPanel::restore_after_btrfs();
    sync_fat32_paths_with_panel(restored_root, Path::new("/boot"), &mut panel)
}

pub(crate) struct CancelBootSync {
    panel: crate::ui::boot_sync::BootSyncPanel,
}

impl CancelBootSync {
    pub(crate) fn finish_btrfs(mut self) {
        self.panel.finish_btrfs();
    }
}

/// `/boot` é FAT32? Erro do `findmnt` vira erro, não "não": no cancelamento,
/// um "não" por engano pularia o sync e deixaria o `/boot` no kernel do
/// sistema que sai, sem pendência que avise.
pub(crate) fn boot_is_fat32() -> Result<bool> {
    Ok(boot_fstype(Path::new("/boot"))?.eq_ignore_ascii_case("vfat"))
}

pub(crate) fn sync_fat32_before_cancel(remaining_root: &Path) -> Result<Option<CancelBootSync>> {
    if !boot_is_fat32()? {
        return Ok(None);
    }
    let mut panel = crate::ui::boot_sync::BootSyncPanel::cancel_before_btrfs();
    sync_fat32_paths_with_panel(remaining_root, Path::new("/boot"), &mut panel)?;
    Ok(Some(CancelBootSync { panel }))
}

fn sync_fat32_paths_with_panel(
    restored_root: &Path,
    boot: &Path,
    panel: &mut crate::ui::boot_sync::BootSyncPanel,
) -> Result<()> {
    if !is_fat32_path(boot) {
        return Ok(());
    }

    // Segura o mutex do limine durante backup, sync e verify. Liberado no drop
    // (fim da função), inclusive em erro.
    let _limine_mutex = lock_limine_mutex()?;

    let groups = discover_kernel_groups(boot)?;
    if let Some(uki) = find_uki(boot, &groups) {
        return Err(uki_unsupported(&uki));
    }
    if groups.is_empty() {
        bail!("nenhum vmlinuz/initramfs ativo encontrado em {}", boot.display());
    }

    let interrupted = boot_backup_remnant(boot);
    set_verified_leftover(None);

    let critical = critical_boot_files(boot, &groups);
    // No resync de interrupção NÃO recriar o backup: o remanescente é o último
    // estado bom conhecido de /boot (pré-primeira tentativa). `backup_boot_files`
    // apaga e recria, então sobrescrevê-lo com o /boot meio-sincronizado atual
    // destruiria o único rollback existente se esta passada também cair.
    if !interrupted {
        panel.start_backup();
        // Cópia de ~130MB: I/O mudo de alguns segundos. Spinner + nome do arquivo
        // em curso (não há subprocesso pra streamar; o "processo" aqui são os
        // arquivos sendo copiados).
        let pb = crate::ui::term::spinner("copiando arquivos de /boot…".to_string());
        let r = backup_boot_files(boot, &critical, |name| pb.set_message(format!("copiando {name}")));
        pb.finish_and_clear();
        if let Err(e) = r {
            panel.fail_current("backup falhou");
            return Err(e);
        }
        panel.finish_backup();
    } else {
        panel.reuse_backup();
    }

    // Daqui até a verificação (ou a volta do backup) o /boot está sendo
    // reescrito: Ctrl-C, kill, terminal fechado e desligar ficam para depois.
    // O backup acima ainda não mexeu em nada e pode ser interrompido.
    let _window = crate::proc::critical_window();
    if let Err(e) = sync_inner(restored_root, boot, &groups, panel) {
        panel.fail_current("sincronização falhou");
        restore_backup_after_failure(boot);
        return Err(e);
    }

    // Verify + limpeza do backup: dois I/O mudos de ~130MB, entre "limine.conf
    // concluído" e "estado sincronizado". Um spinner cobre os dois pra esse
    // trecho não ficar parado.
    panel.start_verify();
    let pb = crate::ui::term::spinner("verificando /boot contra o snapshot…".to_string());
    if let Err(e) = verify_synced(restored_root, boot, &groups) {
        pb.finish_and_clear();
        panel.fail_current("sincronização falhou");
        restore_backup_after_failure(boot);
        return Err(e);
    }

    // Sync verificado: /boot está bootável. Remover o backup é só limpeza —
    // falha aqui não invalida o sync nem pode bloquear o reboot (o caller trata
    // Err como desync), só avisa. Um backup que sobra vira NeedsSync no próximo
    // doctor, que reroda este mesmo caminho seguro.
    pb.set_message("removendo backup de /boot…".to_string());
    pb.disable_steady_tick();
    pb.tick();
    pb.enable_steady_tick(std::time::Duration::from_millis(120));
    let cleanup = fs::remove_dir_all(boot_backup_dir(boot));
    pb.finish_and_clear();
    if let Err(e) = cleanup {
        crate::ui::boot_sync::print_backup_cleanup_failed(&e);
        set_verified_leftover(Some(boot));
    }
    panel.finish_synced();
    Ok(())
}

/// Restaura o backup de /boot após uma falha de sync/verify e reporta. Caminho
/// de erro compartilhado pelas duas falhas possíveis (sync_inner e verify).
fn restore_backup_after_failure(boot: &Path) {
    crate::ui::boot_sync::print_restore_backup_after_failure();
    if let Err(re) = restore_backup_path(boot) {
        crate::ui::boot_sync::print_backup_restore_failed(&re);
    }
}

/// True se há um backup de boot remanescente. O backup só é removido após o
/// `verify_synced`, então sua presença significa que um sync começou e não
/// fechou limpo (queda de energia / interrupção) — o sinal durável que
/// sobrevive a um reboot, ao contrário de qualquer estado em memória.
fn boot_backup_remnant(boot: &Path) -> bool {
    boot_backup_dir(boot).exists()
}

/// O /boot cujo sync este processo verificou, mas cujo backup não conseguiu
/// apagar. Esse backup não é de sync interrompido: a conferência antes do
/// reboot não o cobra. Em outro processo o backup volta a valer como
/// interrupção, e o doctor reroda o sync, que o apaga.
static VERIFIED_LEFTOVER: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn set_verified_leftover(boot: Option<&Path>) {
    *VERIFIED_LEFTOVER.lock().unwrap_or_else(|e| e.into_inner()) = boot.map(Path::to_path_buf);
}

fn is_verified_leftover(boot: &Path) -> bool {
    VERIFIED_LEFTOVER.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(boot)
}

fn sync_inner(
    restored_root: &Path,
    boot: &Path,
    groups: &[KernelGroup],
    panel: &mut crate::ui::boot_sync::BootSyncPanel,
) -> Result<()> {
    let modules_root = restored_root.join("usr/lib/modules");
    if !modules_root.exists() {
        bail!(
            "/usr/lib/modules não existe no snapshot: {}",
            modules_root.display()
        );
    }
    let config = restored_root.join("etc/mkinitcpio.conf");
    if !config.exists() {
        bail!("mkinitcpio.conf não encontrado em {}", config.display());
    }
    let pkgbase_map = read_pkgbase_map(&modules_root)?;

    for group in groups {
        let kver = pkgbase_map.get(&group.kernel_name).with_context(|| {
            format!(
                "snapshot não contém módulos para o kernel '{}' (procurado em {})",
                group.kernel_name,
                modules_root.display()
            )
        })?;
        let snap_vmlinuz = modules_root.join(kver).join("vmlinuz");
        if !snap_vmlinuz.exists() {
            bail!(
                "vmlinuz não encontrado para {kver}: {}",
                snap_vmlinuz.display()
            );
        }
        for dest in &group.vmlinuz_paths {
            panel.start_vmlinuz();
            copy_atomic(&snap_vmlinuz, dest).with_context(|| {
                format!(
                    "copiar vmlinuz {} → {}",
                    snap_vmlinuz.display(),
                    dest.display()
                )
            })?;
            panel.finish_vmlinuz();
        }

        for dest in &group.initramfs_paths {
            panel.start_initramfs();
            // Painel fixo no topo; a saída ao vivo do mkinitcpio vai num spinner
            // que se atualiza no lugar (sem clear_screen por linha, que empilhava
            // em alguns terminais). Limpa o spinner mesmo em falha, antes do `?`.
            let pb = crate::ui::term::spinner(String::new());
            let fallback = is_fallback_image(dest);
            let r = regen_initramfs(&config, kver, restored_root, dest, fallback, |l| {
                pb.set_message(clean_mkinitcpio_line(l));
            });
            pb.finish_and_clear();
            r?;
            panel.finish_initramfs();
        }
    }

    panel.start_limine();
    let pb = crate::ui::term::spinner("atualizando hashes do limine.conf…".to_string());
    let r = refresh_limine_boot_hashes(boot).context("atualizar hashes do limine.conf");
    pb.finish_and_clear();
    r?;
    panel.finish_limine();
    Ok(())
}

/// True se /boot já casa com o kernel de `candidate_root` — i.e. o sync
/// pós-rollback seria no-op. Permite ao caller suprimir o aviso de FAT32
/// antes do rollback, usando o mesmo sinal byte-a-byte que o gate do sync.
/// /boot não-FAT32 → `Ok(true)` (nada a sincronizar/avisar). `Err` só em
/// falha real de leitura; o caller trata isso como fail-safe (mantém o aviso).
pub fn boot_already_synced(candidate_root: &Path) -> Result<bool> {
    boot_already_synced_paths(candidate_root, Path::new("/boot"))
}

pub fn boot_already_synced_paths(candidate_root: &Path, boot: &Path) -> Result<bool> {
    if !is_fat32_path(boot) {
        return Ok(true);
    }
    let groups = discover_kernel_groups(boot)?;
    if groups.is_empty() {
        bail!("nenhum vmlinuz/initramfs ativo encontrado em {}", boot.display());
    }
    boot_ready(candidate_root, boot, &groups)
}

/// Motivo de um `/boot` FAT32 estar dessincronizado, para a UI explicar a ação.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootIssue {
    /// Backup de boot remanescente: um sync anterior começou e não fechou limpo
    /// (queda de energia / interrupção). O initramfs pode ter ficado velho.
    InterruptedSync,
    /// O vmlinuz em /boot diverge do kernel do root alvo.
    KernelMismatch,
    /// Os hashes BLAKE2B do limine.conf não batem com os arquivos do /boot. O
    /// Limine recusa a entrada no estágio do bootloader (boot trava antes do
    /// kernel). Vmlinuz pode até casar — um sync interrompido deixa o hash e o
    /// arquivo dessincronizados entre si.
    HashMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootHealth {
    NativeBoot,
    Synced,
    NeedsSync(BootIssue),
    /// O fstab do root alvo declara /boot como FAT32, mas ele aparece com outro
    /// filesystem — sinal de que /boot não está montado. Não há o que diagnosticar
    /// ou sincronizar até montá-lo; a UI orienta a recuperação.
    Unmounted,
}

#[derive(Debug, Clone)]
pub struct BootDiagnosis {
    pub fstype: String,
    pub root_kernel: String,
    pub boot_kernel: String,
    pub kernel_groups: usize,
    pub initramfs_files: usize,
    pub health: BootHealth,
}

/// True se o fstab do root alvo declara o mountpoint de `boot` como vfat.
/// Distingue um /boot BTRFS nativo de um /boot FAT32 separado apenas desmontado.
/// Best-effort: fstab ausente/ilegível ou sem a entrada → false (mantém o
/// caminho atual de diagnóstico em vez de quebrar com erro).
fn fstab_declares_vfat_boot(root: &Path, boot: &Path) -> bool {
    let mountpoint = boot_mountpoint_in(root, boot);
    let Ok(content) = fs::read_to_string(root.join("etc/fstab")) else {
        return false;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (_spec, mp, fstype) = (fields.next(), fields.next(), fields.next());
        if mp == Some(mountpoint.as_str())
            && fstype.is_some_and(|t| t.eq_ignore_ascii_case("vfat"))
        {
            return true;
        }
    }
    false
}

/// Mountpoint de `boot` no namespace do root alvo, como apareceria no fstab:
/// "/boot" tanto para (root=/, boot=/boot) quanto para (root=/mnt, boot=/mnt/boot).
fn boot_mountpoint_in(root: &Path, boot: &Path) -> String {
    match boot.strip_prefix(root) {
        Ok(rel) => format!("/{}", rel.display()),
        Err(_) => boot.display().to_string(),
    }
}

/// Contexto de um boot de resgate: `/` está montado de um subvolume diferente
/// do que o fstab declara como `/`. Quem deve receber o sync de `/boot` é o
/// subvol padrão (o que boota), não o snapshot de resgate montado agora.
#[derive(Debug, Clone)]
pub struct RescueContext {
    pub current_subvol: String,
    pub default_subvol: String,
    pub device: String,
}

/// Detecta boot de resgate: compara o subvol montado em `/` (`findmnt FSROOT`)
/// com o subvol que o fstab declara para `/`. `None` quando casam (boot normal)
/// ou quando não dá para determinar (sem `subvol=` no fstab — ex.: root direto
/// em partição). É o mesmo princípio do gate de FAT32 (fstab como verdade),
/// aplicado ao root: impede o doctor de sincronizar `/boot` para o ambiente de
/// resgate em vez do `/@` que vai bootar.
pub fn detect_rescue_boot() -> Result<Option<RescueContext>> {
    let Some(default) = fstab_root_subvol() else {
        return Ok(None);
    };
    let current = findmnt_field("FSROOT", Path::new("/"))?;
    if !subvols_diverge(&current, &default) {
        return Ok(None);
    }
    let source = findmnt_field("SOURCE", Path::new("/"))?;
    let device = source.split('[').next().unwrap_or(&source).trim().to_string();
    Ok(Some(RescueContext {
        current_subvol: normalize_subvol(&current),
        default_subvol: normalize_subvol(&default),
        device,
    }))
}

fn findmnt_field(field: &str, target: &Path) -> Result<String> {
    let out = crate::proc::command("findmnt")
        .args(["-no", field, "--target"])
        .arg(target)
        .output()
        .context("findmnt falhou")?;
    if !out.status.success() {
        bail!(
            "findmnt {field} {}: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if val.is_empty() {
        bail!("findmnt {field} vazio para {}", target.display());
    }
    Ok(val)
}

fn fstab_root_subvol() -> Option<String> {
    let content = fs::read_to_string("/etc/fstab").ok()?;
    parse_fstab_root_subvol(&content)
}

/// Subvol que o fstab declara para `/` (normalizado, sem "/" nas pontas — ex: "@").
/// É o root que boota por padrão. Serve para operar no `@` certo mesmo de dentro
/// de um boot de resgate, onde `/` é um snapshot e não o `@`.
pub fn default_root_subvol() -> Option<String> {
    fstab_root_subvol().map(|s| normalize_subvol(&s))
}

/// Extrai o `subvol=` da entrada `/` do fstab. Pura, para teste.
fn parse_fstab_root_subvol(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (_spec, mp, _fstype, opts) =
            (fields.next(), fields.next(), fields.next(), fields.next());
        if mp != Some("/") {
            continue;
        }
        for opt in opts?.split(',') {
            if let Some(v) = opt.strip_prefix("subvol=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Subvol sem a `/` inicial, para comparar fstab ("/@") e FSROOT ("/@/...").
fn normalize_subvol(s: &str) -> String {
    s.trim().trim_matches('/').to_string()
}

fn subvols_diverge(current: &str, default: &str) -> bool {
    normalize_subvol(current) != normalize_subvol(default)
}

/// Kernel rodando agora (uname -r), de `/proc/sys/kernel/osrelease`.
pub fn running_kernel() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
}

/// Os kernels do /boot, pela versão gravada em cada `vmlinuz`; `?` se nenhum
/// cabeçalho for legível.
pub fn boot_kernel_label(boot: &Path) -> String {
    boot_vmlinuz_versions(boot)
}

/// Kernels presentes em `<root>/usr/lib/modules`, ordenados e juntos por
/// vírgula — rótulo curto para a UI mostrar a transição (montado vs boota).
/// `?` quando o diretório não existe ou está vazio.
pub fn kernel_label(root: &Path) -> String {
    let modules = root.join("usr/lib/modules");
    let Ok(entries) = fs::read_dir(&modules) else {
        return "?".to_string();
    };
    let mut kvers: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    kvers.sort();
    if kvers.is_empty() {
        return "?".to_string();
    }
    kvers.join(", ")
}

pub fn diagnose_boot(root: &Path, boot: &Path) -> Result<BootDiagnosis> {
    let fstype = boot_fstype(boot)?;
    let root_kernel = kernel_label(root);
    if !fstype.eq_ignore_ascii_case("vfat") {
        // /boot FAT32 separado que não está montado: `findmnt --target` resolve
        // para o mount pai (o root BTRFS), então `fstype` vem "btrfs" e seria
        // classificado como nativo — falso "nada a fazer". O fstab do root alvo
        // é a fonte da verdade sobre o que /boot deveria ser.
        if fstab_declares_vfat_boot(root, boot) {
            return Ok(BootDiagnosis {
                fstype,
                root_kernel,
                boot_kernel: "?".to_string(),
                kernel_groups: 0,
                initramfs_files: 0,
                health: BootHealth::Unmounted,
            });
        }
        if !fstype.eq_ignore_ascii_case("btrfs") {
            bail!(
                "{} usa filesystem de boot '{fstype}', não suportado pelo doctor",
                boot.display()
            );
        }
        return Ok(BootDiagnosis {
            fstype,
            boot_kernel: root_kernel.clone(),
            root_kernel,
            kernel_groups: 0,
            initramfs_files: 0,
            health: BootHealth::NativeBoot,
        });
    }

    let groups = discover_kernel_groups(boot)?;
    if groups.is_empty() {
        bail!("nenhum vmlinuz/initramfs ativo encontrado em {}", boot.display());
    }
    let initramfs_files = groups
        .iter()
        .map(|group| group.initramfs_paths.len())
        .sum();
    // Backup remanescente denuncia um sync interrompido antes da comparação de
    // vmlinuz: na janela entre copiar o vmlinuz e regenerar o initramfs, o
    // vmlinuz pode já casar enquanto o initramfs segue velho. Tratar como
    // problema corrigível em vez de confiar no vmlinuz isolado.
    let health = if boot_backup_remnant(boot) {
        BootHealth::NeedsSync(BootIssue::InterruptedSync)
    } else if !boot_matches_snapshot(root, &groups)? {
        BootHealth::NeedsSync(BootIssue::KernelMismatch)
    } else if !limine_hashes_match(boot)? {
        // Vmlinuz casa, mas o Limine valida cada entrada pelo hash BLAKE2B do
        // limine.conf no boot. Hash velho com arquivo novo (sync interrompido)
        // faz o bootloader recusar a entrada antes de carregar o kernel.
        BootHealth::NeedsSync(BootIssue::HashMismatch)
    } else {
        BootHealth::Synced
    };
    Ok(BootDiagnosis {
        fstype,
        root_kernel,
        boot_kernel: boot_kernel_label(boot),
        kernel_groups: groups.len(),
        initramfs_files,
        health,
    })
}

/// True se cada vmlinuz ativo em /boot já é byte-idêntico ao vmlinuz do kver
/// correspondente no snapshot restaurado — a pergunta "o /boot já casa com o
/// root?". Serve a dois usos: gate de entrada (pular o sync quando nada mudou)
/// e verificação pós-sync. O sinal certo é o snapshot, não `uname -r` (que só
/// reflete o kernel que carregou no boot atual). `Err` só para falha real de
/// leitura; kernel ausente no snapshot ou conteúdo divergente é `Ok(false)`
/// (mismatch) — leva ao caminho de sync, que falha com mensagem por-kernel.
///
/// LIMITAÇÃO: compara só o `vmlinuz`, não o initramfs. O initramfs não é um
/// artefato armazenado no snapshot (é regenerado), então não há o que comparar
/// byte a byte. Consequências: (a) num restore de mesmo kernel o gate pula a
/// regeneração, mantendo o initramfs do sistema vivo — se o snapshot tiver
/// `mkinitcpio.conf`/hooks diferentes, o initramfs pode não casar; (b) um
/// mkinitcpio que sai 0 com initramfs errado passa no verify. O caso crítico
/// (módulos version-locked) é coberto pelo vmlinuz; o gap do initramfs só
/// some de vez com `/boot` no BTRFS (ver ADR boot-and-standalone-decision §B2.3).
fn boot_matches_snapshot(restored_root: &Path, groups: &[KernelGroup]) -> Result<bool> {
    let modules_root = restored_root.join("usr/lib/modules");
    let pkgbase_map = read_pkgbase_map(&modules_root)?;
    for group in groups {
        let Some(kver) = pkgbase_map.get(&group.kernel_name) else {
            return Ok(false);
        };
        let snap_vmlinuz = modules_root.join(kver).join("vmlinuz");
        let expected =
            fs::read(&snap_vmlinuz).with_context(|| format!("ler {}", snap_vmlinuz.display()))?;
        for dest in &group.vmlinuz_paths {
            if !dest.exists() {
                return Ok(false);
            }
            let got = fs::read(dest).with_context(|| format!("ler {}", dest.display()))?;
            if got != expected {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `/boot` está pronto pra bootar `restored_root`? Une os dois sinais que o
/// Limine valida no boot: vmlinuz idêntico ao do snapshot E hashes do
/// limine.conf coerentes com os arquivos. Esse predicado serve para diagnóstico
/// e fluxo pendente; o sync FAT32 não usa isso como licença para pular
/// mkinitcpio, porque initramfs pode divergir sem troca de vmlinuz.
fn boot_ready(restored_root: &Path, boot: &Path, groups: &[KernelGroup]) -> Result<bool> {
    Ok(boot_matches_snapshot(restored_root, groups)? && limine_hashes_match(boot)?)
}

/// Verificação pós-sync: se o /boot não casa com o snapshot depois de copiar
/// kernel e regenerar initramfs, o sync não surtiu efeito (parcial/interrompido).
/// Bootar nesse estado cai em emergency mode (kernel não acha seus módulos, ex:
/// "unknown filesystem type vfat"), então vira erro explícito em vez de um
/// reboot silencioso pra um sistema que não sobe.
fn verify_synced(restored_root: &Path, boot: &Path, groups: &[KernelGroup]) -> Result<()> {
    if !boot_matches_snapshot(restored_root, groups)? {
        bail!("/boot dessincronizado: não corresponde ao snapshot após o sync");
    }
    // Mesmo com vmlinuz e initramfs no lugar, o Limine recusa entradas cujo hash
    // no limine.conf não bate com o arquivo. Verificar aqui evita declarar o
    // restore pronto pra reboot e o bootloader travar antes do kernel.
    if !limine_hashes_match(boot)? {
        bail!("/boot dessincronizado: hashes do limine.conf não batem com os arquivos");
    }
    Ok(())
}

/// Normaliza uma linha de progresso do mkinitcpio pra linha viva: remove a
/// indentação inicial e os marcadores `==>` / `->`, deixando só o texto num
/// alinhamento constante. Sem isso, a margem do texto pula entre passos maiores
/// (`==>`, sem indentação) e sub-passos (`  -> `, indentados). O spinner já
/// sinaliza atividade — o marcador é ruído.
fn clean_mkinitcpio_line(l: &str) -> String {
    let t = l.trim();
    let t = t.strip_prefix("==>").unwrap_or(t);
    let t = t.strip_prefix("->").unwrap_or(t);
    t.trim_start().to_string()
}

/// Temporário no mesmo diretório do destino, para o rename final ser atômico.
/// O `.` inicial impede que `scan_flat_boot_dir` o classifique como artefato.
fn tmp_sibling(dest: &Path) -> Result<PathBuf> {
    let file_name = dest
        .file_name()
        .with_context(|| format!("destino sem nome de arquivo: {}", dest.display()))?;
    Ok(dest.with_file_name(format!(".{}.snapg_tmp", file_name.to_string_lossy())))
}

/// Copia para um temporário e renomeia por cima do destino. Copiar direto
/// deixaria um kernel truncado no caminho ativo se a cópia fosse interrompida.
fn copy_atomic(src: &Path, dest: &Path) -> Result<()> {
    let tmp = tmp_sibling(dest)?;
    if let Err(e) = fs::copy(src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    fs::rename(&tmp, dest).with_context(|| format!("mover {} → {}", tmp.display(), dest.display()))
}

/// LIMITAÇÃO: o mkinitcpio roda no sistema vivo. Só o `mkinitcpio.conf` e os
/// módulos do kernel vêm de `restored_root`; hooks, binários, firmware e os
/// drop-ins de `/etc/mkinitcpio.conf.d` são os do sistema atual, e as opções do
/// preset (`/etc/mkinitcpio.d/*.preset`) não são aplicadas. Um restore para
/// antes de uma mudança nesses pontos gera um initramfs que não é idêntico ao
/// da época. Fechar isso exige rodar o mkinitcpio em chroot do root restaurado.
fn regen_initramfs(
    config: &Path,
    kver: &str,
    restored_root: &Path,
    out: &Path,
    fallback: bool,
    on_line: impl FnMut(&str),
) -> Result<()> {
    // Gera para um temporário no mesmo diretório e renomeia atomicamente.
    // Escrever direto em `out` deixaria um initramfs parcial no caminho ativo
    // se o mkinitcpio fosse interrompido (SIGKILL no reboot, queda de luz) —
    // bootar com initramfs truncado cai em emergency mode. O `.` inicial impede
    // que o temp seja classificado como artefato de boot por `scan_boot_dir`.
    let tmp = tmp_sibling(out)?;

    // Dentro da janela crítica: `proc::command` tira o mkinitcpio do grupo do
    // terminal (o Ctrl-C não o mata no meio) e dá a ele o stdin do /dev/null.
    let mut cmd = crate::proc::command("mkinitcpio");
    cmd.args(["--nopost", "-c"])
        .arg(config)
        .args(["-k", kver, "-r"])
        .arg(restored_root)
        .arg("-g")
        .arg(&tmp);
    if fallback {
        cmd.args(["-S", "autodetect"]);
    }
    if let Err(e) = crate::proc::run_streamed(cmd, on_line) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("mkinitcpio {kver} → {}", out.display()));
    }

    fs::rename(&tmp, out).with_context(|| {
        format!(
            "mover initramfs {} → {}",
            tmp.display(),
            out.display()
        )
    })?;
    Ok(())
}

/// Mapa pkgbase → kver. Lê /usr/lib/modules/<kver>/pkgbase do snapshot e
/// inverte para "linux-cachyos" → "7.0.1-1-cachyos". O snapshot precisa
/// ter `pkgbase` em cada dir de módulos (padrão Arch desde 2021); kver dirs
/// sem pkgbase são ignorados.
fn read_pkgbase_map(modules_root: &Path) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for entry in
        fs::read_dir(modules_root).with_context(|| format!("ler {}", modules_root.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let pkgbase_file = entry.path().join("pkgbase");
        if !pkgbase_file.exists() {
            continue;
        }
        let pkgbase = fs::read_to_string(&pkgbase_file)
            .with_context(|| format!("ler {}", pkgbase_file.display()))?
            .trim()
            .to_string();
        let kver = entry.file_name().to_string_lossy().into_owned();
        map.insert(pkgbase, kver);
    }
    Ok(map)
}

/// Grupo de artefatos em /boot pertencentes ao mesmo kernel.
struct KernelGroup {
    kernel_name: String,
    vmlinuz_paths: Vec<PathBuf>,
    initramfs_paths: Vec<PathBuf>,
}

/// Descobre os artefatos de kernel em /boot de forma afirmativa.
/// Prioriza o bootloader ativo (Limine, BLS/machine-id, UKI, Flat) e NUNCA
/// faz varredura recursiva cega em diretórios de outros sistemas operacionais (ex: Windows/EFI).
fn discover_kernel_groups(boot: &Path) -> Result<Vec<KernelGroup>> {
    let mut by_name: HashMap<String, KernelGroup> = HashMap::new();
    scan_limine_conf(boot, &mut by_name)?;
    scan_bls_dirs(boot, &mut by_name)?;
    scan_uki_dir(boot, &mut by_name)?;
    scan_flat_boot_dir(boot, &mut by_name)?;

    let mut groups: Vec<KernelGroup> = by_name.into_values().collect();
    for group in &mut groups {
        group.vmlinuz_paths.sort_unstable();
        group.vmlinuz_paths.dedup();
        group.initramfs_paths.sort_unstable();
        group.initramfs_paths.dedup();
    }
    groups.sort_by(|a, b| a.kernel_name.cmp(&b.kernel_name));
    Ok(groups)
}

/// Varre entradas BLS Type #1 diretamente em /boot/<machine-id>/<kernel_name>/
fn scan_bls_dirs(boot: &Path, out: &mut HashMap<String, KernelGroup>) -> Result<()> {
    let Ok(entries) = fs::read_dir(boot) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 32 && name.chars().all(|c| c.is_ascii_hexdigit()) {
            let machine_dir = entry.path();
            if let Ok(kernel_dirs) = fs::read_dir(&machine_dir) {
                for k_entry in kernel_dirs.flatten() {
                    let k_name = k_entry.file_name().to_string_lossy().into_owned();
                    if k_name == "limine_history"
                        || !k_entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                    {
                        continue;
                    }
                    let k_dir = k_entry.path();
                    let vmlinuz = k_dir.join("vmlinuz");
                    let initramfs = k_dir.join("initramfs");
                    if vmlinuz.exists() || initramfs.exists() {
                        let group = out.entry(k_name.clone()).or_insert_with(|| KernelGroup {
                            kernel_name: k_name,
                            vmlinuz_paths: Vec::new(),
                            initramfs_paths: Vec::new(),
                        });
                        if vmlinuz.exists() && !group.vmlinuz_paths.contains(&vmlinuz) {
                            group.vmlinuz_paths.push(vmlinuz);
                        }
                        if initramfs.exists() && !group.initramfs_paths.contains(&initramfs) {
                            group.initramfs_paths.push(initramfs);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Varre o layout Flat tradicional do Arch apenas no topo de /boot (sem recursão).
fn scan_flat_boot_dir(boot: &Path, out: &mut HashMap<String, KernelGroup>) -> Result<()> {
    let Ok(entries) = fs::read_dir(boot) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Some((kernel_name, is_vmlinuz)) = classify_boot_file(&name) {
            let group = out.entry(kernel_name.to_string()).or_insert_with(|| KernelGroup {
                kernel_name: kernel_name.to_string(),
                vmlinuz_paths: Vec::new(),
                initramfs_paths: Vec::new(),
            });
            if is_vmlinuz && !group.vmlinuz_paths.contains(&path) {
                group.vmlinuz_paths.push(path);
            } else if !is_vmlinuz && !group.initramfs_paths.contains(&path) {
                group.initramfs_paths.push(path);
            }
        }
    }
    Ok(())
}

/// Varre UKIs especificamente dentro do diretório padrão /boot/EFI/Linux/*.efi
fn scan_uki_dir(boot: &Path, out: &mut HashMap<String, KernelGroup>) -> Result<()> {
    let uki_dir = boot.join("EFI/Linux");
    if !uki_dir.exists() {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(&uki_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".efi")
            && !name.contains("fallback")
            && let Some(base) = name.strip_suffix(".efi")
        {
            let kernel = if let Some((_, k)) = base.split_once('_') {
                k
            } else {
                base
            };
            if kernel.starts_with("linux") || kernel.starts_with("vmlinuz") {
                let group = out.entry(kernel.to_string()).or_insert_with(|| KernelGroup {
                    kernel_name: kernel.to_string(),
                    vmlinuz_paths: Vec::new(),
                    initramfs_paths: Vec::new(),
                });
                if !group.vmlinuz_paths.contains(&path) {
                    group.vmlinuz_paths.push(path);
                }
            }
        }
    }
    Ok(())
}

/// Classifica um arquivo em /boot pelo nome como `(kernel_name, is_vmlinuz)`.
/// - `vmlinuz-linux-cachyos`       → `("linux-cachyos", true)`
/// - `initramfs-linux-cachyos.img` → `("linux-cachyos", false)`
///
/// Fallback initramfs (`initramfs-*-fallback*`) é ignorado.
fn classify_boot_file(name: &str) -> Option<(&str, bool)> {
    if let Some(rest) = name.strip_prefix("vmlinuz-") {
        return Some((strip_img_ext(rest), true));
    }
    if let Some(rest) = name.strip_prefix("initramfs-") {
        let stripped = strip_img_ext(rest);
        if stripped.contains("fallback") {
            return None;
        }
        return Some((stripped, false));
    }
    None
}

fn strip_img_ext(s: &str) -> &str {
    s.strip_suffix(".img").unwrap_or(s)
}

/// Extrai entradas de kernel ativas diretamente do limine.conf (se existir),
/// ignorando subentradas de histórico/snapshots e entradas de outros SOs (protocol: efi).
fn scan_limine_conf(boot: &Path, out: &mut HashMap<String, KernelGroup>) -> Result<()> {
    let conf_path = limine_conf_path(boot);
    if !conf_path.exists() {
        return Ok(());
    }
    let content =
        fs::read_to_string(&conf_path).with_context(|| format!("ler {}", conf_path.display()))?;
    let mut in_snapshots = false;
    let mut current_kernel_name: Option<String> = None;
    let mut current_protocol: Option<String> = None;
    let mut pending: Vec<(bool, PathBuf)> = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//Snapshots") || trimmed.starts_with("///Snapshots") {
            in_snapshots = true;
            continue;
        }
        if in_snapshots {
            if trimmed.starts_with("/+")
                || (trimmed.starts_with('/')
                    && !trimmed.starts_with("///")
                    && !trimmed.starts_with("////"))
            {
                in_snapshots = false;
            } else {
                continue;
            }
        }
        if !in_snapshots {
            if trimmed.starts_with('/')
                && !trimmed.starts_with("///")
                && !trimmed.starts_with("////")
            {
                flush_limine_entry(
                    current_protocol.as_deref(),
                    current_kernel_name.as_deref(),
                    &mut pending,
                    out,
                );
                current_protocol = None;
                current_kernel_name = None;
            }
            if let Some(proto) = trimmed.strip_prefix("protocol:") {
                current_protocol = Some(proto.trim().to_lowercase());
            }
            if let Some(entry_name) = trimmed.strip_prefix("//") {
                let name = entry_name.trim();
                if !name.is_empty() && !name.starts_with('/') {
                    current_kernel_name = Some(name.to_string());
                }
            }
            if let Some(k_id) = trimmed.strip_prefix("comment: kernel-id=") {
                let id = k_id.trim();
                if !id.is_empty() {
                    current_kernel_name = Some(id.to_string());
                }
            }
        }

        // Só acumula; quem decide é `flush_limine_entry`, ao fim da entrada,
        // quando o protocolo já é conhecido — a ordem das chaves é livre no Limine.
        // `image_path` fica de fora: só existe em chainload, nunca é initramfs.
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let is_vmlinuz = matches!(key.trim(), "path" | "kernel_path");
        if !is_vmlinuz && key.trim() != "module_path" {
            continue;
        }
        let val = value.trim();
        let uri_without_hash = val.split_once('#').map(|(u, _)| u).unwrap_or(val).trim();
        let Some(rel) = uri_without_hash.strip_prefix("boot():/") else {
            continue;
        };
        let full_path = boot.join(rel);
        if !is_vmlinuz && !is_regenerable_initramfs(&full_path) {
            continue;
        }
        if full_path.exists() {
            pending.push((is_vmlinuz, full_path));
        }
    }
    flush_limine_entry(
        current_protocol.as_deref(),
        current_kernel_name.as_deref(),
        &mut pending,
        out,
    );
    Ok(())
}

/// Um `module_path` só é alvo de mkinitcpio se for um initramfs. Microcode
/// (`amd-ucode.img`) também é módulo de uma entrada linux; regenerá-lo o
/// trocaria por uma cópia do initramfs. O fallback É regenerado (ver
/// `is_fallback_image`): deixá-lo de fora o manteria com os módulos do kernel
/// antigo depois de um restore que troca de kernel.
fn is_regenerable_initramfs(path: &Path) -> bool {
    let name = lowercase_file_name(path);
    !["ucode", "microcode"].iter().any(|skip| name.contains(skip))
}

/// Imagem de fallback: regenerada sem o hook autodetect, como o preset do
/// mkinitcpio faz, para continuar servindo de fallback.
fn is_fallback_image(path: &Path) -> bool {
    lowercase_file_name(path).contains("fallback")
}

fn lowercase_file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Registra os paths acumulados de uma entrada do limine.conf, mas só se ela
/// declarou `protocol: linux`. Lista afirmativa: chainload de outro SO (`efi`,
/// `efi_chainload`, `bios`…) ou entrada sem protocolo nunca vira alvo de
/// `fs::copy`/mkinitcpio, qualquer que seja a ordem das chaves.
fn flush_limine_entry(
    protocol: Option<&str>,
    kernel_name: Option<&str>,
    pending: &mut Vec<(bool, PathBuf)>,
    out: &mut HashMap<String, KernelGroup>,
) {
    let paths = std::mem::take(pending);
    if protocol != Some("linux") {
        return;
    }
    // O nome do arquivo (`vmlinuz-<pkgbase>`, convenção Arch) identifica o
    // kernel melhor que o título da entrada, que é texto livre ("Arch Linux").
    let name_from_file = paths
        .iter()
        .filter(|(is_vmlinuz, _)| *is_vmlinuz)
        .filter_map(|(_, p)| p.file_name()?.to_str())
        .find_map(|name| classify_boot_file(name).map(|(kernel, _)| kernel.to_string()));
    let kernel_name = name_from_file.as_deref().or(kernel_name);
    for (is_vmlinuz, full_path) in paths {
        let k_name = kernel_name.map(str::to_string).unwrap_or_else(|| {
            full_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "default".to_string())
        });
        let group = out.entry(k_name.clone()).or_insert_with(|| KernelGroup {
            kernel_name: k_name,
            vmlinuz_paths: Vec::new(),
            initramfs_paths: Vec::new(),
        });
        let list = if is_vmlinuz {
            &mut group.vmlinuz_paths
        } else {
            &mut group.initramfs_paths
        };
        if !list.contains(&full_path) {
            list.push(full_path);
        }
    }
}

/// Conjunto de arquivos críticos para backup: vmlinuz/initramfs ativos de
/// todos os kernels descobertos + limine.conf (e .old, se existir).
fn critical_boot_files(boot: &Path, groups: &[KernelGroup]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for g in groups {
        files.extend(g.vmlinuz_paths.iter().cloned());
        files.extend(g.initramfs_paths.iter().cloned());
    }
    let conf = limine_conf_path(boot);
    for p in [conf.with_file_name("limine.conf.old"), conf] {
        if p.exists() {
            files.push(p);
        }
    }
    files
}

/// Onde o limine.conf vive dentro da partição de boot. O Limine aceita mais de
/// um lugar; olhar só a raiz deixava os hashes sem atualizar nos outros layouts
/// e o verify passava ("sem limine.conf, nada a validar") com o bootloader
/// prestes a recusar a entrada. Lista afirmativa, na ordem de busca; sem
/// nenhum, devolve o caminho da raiz (inexistente → callers tratam como "sem
/// limine").
pub fn limine_conf_path(boot: &Path) -> PathBuf {
    const CANDIDATES: [&str; 6] = [
        "limine.conf",
        "limine/limine.conf",
        "boot/limine.conf",
        "boot/limine/limine.conf",
        "EFI/BOOT/limine.conf",
        "EFI/limine/limine.conf",
    ];
    CANDIDATES
        .iter()
        .map(|rel| boot.join(rel))
        .find(|p| p.exists())
        .unwrap_or_else(|| boot.join(CANDIDATES[0]))
}

fn boot_backup_dir(boot: &Path) -> PathBuf {
    boot.join(".snapg_boot_backup")
}

/// Copia para um diretório temporário e só o renomeia para o nome final com
/// todos os arquivos no lugar. O nome final é o sinal de "sync interrompido"
/// e a fonte do rollback: um backup pela metade (Ctrl-C/queda durante a cópia)
/// seria reutilizado e restauraria um arquivo truncado por cima do ativo.
fn backup_boot_files(boot: &Path, files: &[PathBuf], mut on_file: impl FnMut(&str)) -> Result<()> {
    let final_dir = boot_backup_dir(boot);
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&final_dir);
    }
    let backup = boot.join(".snapg_boot_backup.tmp");
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    fs::create_dir_all(&backup).context("criar diretório de backup do boot")?;

    for src in files {
        if let Some(name) = src.file_name().and_then(|n| n.to_str()) {
            on_file(name);
        }
        let rel = src
            .strip_prefix(boot)
            .with_context(|| format!("{} não está dentro de {}", src.display(), boot.display()))?;
        let dest = backup.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| format!("criar {}", parent.display()))?;
        }
        fs::copy(src, &dest)
            .with_context(|| format!("backup {} → {}", src.display(), dest.display()))?;
    }
    fs::rename(&backup, &final_dir).context("fechar backup do boot")?;
    Ok(())
}

pub fn restore_backup_path(boot: &Path) -> Result<()> {
    if !is_fat32_path(boot) {
        return Ok(());
    }
    let backup = boot_backup_dir(boot);
    if !backup.exists() {
        return Ok(());
    }
    restore_backup_dir(&backup, boot)?;
    let _ = fs::remove_dir_all(&backup);
    crate::ui::boot_sync::print_backup_restored();
    Ok(())
}

fn restore_backup_dir(src: &Path, dest: &Path) -> Result<()> {
    for entry in fs::read_dir(src).with_context(|| format!("ler backup {}", src.display()))? {
        let entry = entry?;
        let src_path = entry.path();
        let dest_path = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&dest_path)
                .with_context(|| format!("criar {}", dest_path.display()))?;
            restore_backup_dir(&src_path, &dest_path)?;
        } else {
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("criar {}", parent.display()))?;
            }
            fs::copy(&src_path, &dest_path).with_context(|| {
                format!(
                    "restaurar backup {} → {}",
                    src_path.display(),
                    dest_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn refresh_limine_boot_hashes(boot: &Path) -> Result<()> {
    let path = limine_conf_path(boot);
    if !path.exists() {
        return Ok(());
    }
    let content = fs::read_to_string(&path).with_context(|| format!("ler {}", path.display()))?;
    let had_trailing_newline = content.ends_with('\n');
    let mut changed = false;
    let mut lines = Vec::new();
    let mut current_protocol = String::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(proto) = trimmed.strip_prefix("protocol:") {
            current_protocol = proto.trim().to_lowercase();
        } else if trimmed.starts_with('/') {
            current_protocol.clear();
        }

        // Não injeta hash em entradas EFI limpas (ex: Windows / chainloader)
        let refreshed = if current_protocol == "efi" && !line.contains('#') {
            line.to_string()
        } else {
            refresh_limine_hash_for_line(boot, line)?
        };

        if refreshed != line {
            changed = true;
        }
        lines.push(refreshed);
    }
    if !changed {
        return Ok(());
    }
    let mut updated = lines.join("\n");
    if had_trailing_newline {
        updated.push('\n');
    }
    let tmp = path.with_extension("conf.snapg_tmp");
    fs::write(&tmp, updated).context("escrever limine.conf temporário")?;
    fs::rename(&tmp, &path).with_context(|| format!("substituir {}", path.display()))?;
    Ok(())
}

/// Algo achado antes de o snapg reiniciar: o que está errado e como resolver.
#[derive(Debug, PartialEq)]
pub struct RebootBlock {
    pub problem: String,
    pub fix: &'static str,
}

/// `blocks` fariam o próximo boot falhar e barram o reboot; `warnings` são
/// avisos que não impedem (um arquivo de uma entrada de snapshot que sumiu).
#[derive(Debug, Default, PartialEq)]
pub struct RebootCheck {
    pub blocks: Vec<RebootBlock>,
    pub warnings: Vec<RebootBlock>,
}

const FIX_DOCTOR: &str = "rode snapg doctor antes de reiniciar";

/// Conferência antes de qualquer reboot que o snapg faça ou recomende. O sync
/// do /boot confere contra o root que recebeu o sync; esta confere contra o
/// root que vai bootar de fato (o `subvol=` da entrada do Limine deste
/// sistema, conferido com o fstab), venha o descasamento de onde vier. No
/// incidente de junho, o doctor rodado de um snapshot de resgate sincronizou o
/// /boot para o kernel do resgate, e o `@` que bootava tinha outro.
///
/// Só vale com o /boot fora do Btrfs (FAT32): no Btrfs o kernel viaja com o
/// snapshot, e o diagnóstico do doctor nem cobre outros filesystems. Só lê:
/// monta o top-level para olhar o `@` e segura o mutex do Limine, cujos hooks
/// podem estar reescrevendo o `limine.conf` logo depois de um restore.
pub fn check_before_reboot() -> Result<RebootCheck> {
    let boot = Path::new("/boot");
    // Antes de travar, ler e montar: onde a conferência não se aplica, uma
    // falha nesses passos não pode barrar o reboot.
    if !is_fat32_path(boot) && !fstab_declares_vfat_boot(Path::new("/"), boot) {
        return Ok(RebootCheck::default());
    }
    let uuid = crate::btrfs::fs_uuid("/")?;
    // Antes de ler o limine.conf: lido no meio de uma reescrita, ele não traria
    // a entrada do root, e a conferência cairia no fstab do sistema em execução.
    let _limine = lock_limine_mutex()?;
    let conf = match fs::read_to_string(limine_conf_path(boot)) {
        Ok(conf) => conf,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("ler o limine.conf"),
    };
    let fstab = default_root_subvol();
    let Some(subvol) = limine_root_subvol(&conf, &uuid, fstab.as_deref()).or(fstab) else {
        return Ok(RebootCheck::default()); // root fora de subvolume: nada a casar
    };
    let mount = crate::rollback::toplevel_mount_path(&uuid);
    crate::btrfs::mount_toplevel(&uuid, &mount).context("montar o top-level para conferir o boot")?;
    let check = check_root_against_boot(&mount.join(&subvol), &subvol, boot);
    let _ = crate::btrfs::umount_toplevel(&mount);
    check
}

fn check_root_against_boot(root: &Path, subvol: &str, boot: &Path) -> Result<RebootCheck> {
    let mut check = RebootCheck::default();
    if !root.exists() {
        check.blocks.push(RebootBlock {
            problem: format!("o subvolume que vai bootar ({subvol}) não existe"),
            fix: FIX_DOCTOR,
        });
        return Ok(check);
    }
    let fstab = fs::read_to_string(root.join("etc/fstab")).ok().and_then(|f| parse_fstab_root_subvol(&f));
    if let Some(fstab) = fstab.map(|f| normalize_subvol(&f))
        && fstab != subvol
    {
        check.blocks.push(RebootBlock {
            problem: format!("o Limine boota o subvolume {subvol}, mas o fstab dele monta {fstab} como /"),
            fix: "confira o rootflags=subvol= do limine.conf e o /etc/fstab antes de reiniciar",
        });
    }
    // Os passos do diagnose_boot, com duas diferenças: o backup que sobrou de
    // um sync que este processo verificou não barra (a limpeza que falha não
    // pode bloquear o reboot), e os hashes saem de um relatório só, que também
    // traz os arquivos ausentes.
    if !is_fat32_path(boot) {
        check.blocks.push(RebootBlock { problem: "o /boot não está montado".to_string(), fix: FIX_DOCTOR });
        return Ok(check);
    }
    let groups = discover_kernel_groups(boot)?;
    if groups.is_empty() {
        check.blocks.push(RebootBlock { problem: "nenhum vmlinuz/initramfs ativo no /boot".to_string(), fix: FIX_DOCTOR });
        return Ok(check);
    }
    if boot_backup_remnant(boot) && !is_verified_leftover(boot) {
        check.blocks.push(RebootBlock {
            problem: "um sync do /boot foi interrompido e não terminou".to_string(),
            fix: FIX_DOCTOR,
        });
    }
    if !boot_matches_snapshot(root, &groups)? {
        check.blocks.push(RebootBlock {
            problem: format!(
                "o / que vai bootar ({subvol}, kernel {}) não casa com o kernel do /boot ({})",
                kernel_label(root),
                boot_vmlinuz_versions(boot)
            ),
            fix: FIX_DOCTOR,
        });
    }
    let Some(report) = limine_hash_report(boot)? else {
        return Ok(check);
    };
    if !report.mismatched.is_empty() {
        check.blocks.push(RebootBlock {
            problem: "os hashes do limine.conf não conferem com os arquivos do /boot".to_string(),
            fix: FIX_DOCTOR,
        });
    }
    // Um kernel principal que sumiu já barra acima (o scan não acha o
    // vmlinuz). O que sobra é de outras entradas, em geral de snapshot: o boot
    // padrão não depende delas, e o doctor também não as cobra.
    if let Some(first) = report.missing.first() {
        let more = match report.missing.len() {
            1 => String::new(),
            n => format!(" (e mais {})", n - 1),
        };
        check.warnings.push(RebootBlock {
            problem: format!("o limine.conf cita {first}{more}, que não existe no /boot: essa entrada não vai bootar"),
            fix: "regenere as entradas com sudo limine-update",
        });
    }
    Ok(check)
}

/// Versões dos kernels no /boot, lidas de dentro de cada `vmlinuz`.
fn boot_vmlinuz_versions(boot: &Path) -> String {
    // A string da versão fica nos primeiros KB: ler o vmlinuz inteiro seriam
    // ~15 MB do FAT32 por kernel.
    let header = |path: &PathBuf| -> Option<Vec<u8>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        fs::File::open(path).ok()?.take(VMLINUZ_HEADER_BYTES).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    };
    let mut versions: Vec<String> = discover_kernel_groups(boot)
        .unwrap_or_default()
        .iter()
        .flat_map(|g| &g.vmlinuz_paths)
        .filter_map(header)
        .filter_map(|bytes| vmlinuz_version(&bytes))
        .collect();
    versions.sort();
    versions.dedup();
    if versions.is_empty() {
        return "?".to_string();
    }
    versions.join(", ")
}

/// Onde a string da versão de um bzImage cabe com folga (o setup do kernel tem
/// poucos KB).
const VMLINUZ_HEADER_BYTES: u64 = 64 * 1024;

/// A versão gravada no cabeçalho de boot de um bzImage x86: o campo
/// `kernel_version` (0x20E) aponta, a partir de 0x200, para a string
/// `7.3.4-1-cachyos (linux@cachyos) #1 SMP …`. Exige a assinatura `HdrS`.
fn vmlinuz_version(bytes: &[u8]) -> Option<String> {
    if bytes.get(0x202..0x206)? != b"HdrS" {
        return None;
    }
    let offset = u16::from_le_bytes([*bytes.get(0x20E)?, *bytes.get(0x20F)?]) as usize + 0x200;
    let text = bytes.get(offset..)?;
    let end = text.iter().position(|&b| b == 0 || b == b' ')?;
    let version = std::str::from_utf8(&text[..end]).ok()?;
    (!version.is_empty()).then(|| version.to_string())
}

/// O `subvol=` do root na linha de comando do Limine: das entradas que montam
/// este filesystem (`root=UUID=`, quando a entrada diz), fora as de snapshot
/// (qualquer caminho com `snapshots`, como `@/.snapshots/N` e
/// `@snapshots/N`). Entre os que sobram, vale o que o fstab também declara;
/// senão, o primeiro. Aceita `subvol=/@` e `compress=zstd,subvol=@`.
fn limine_root_subvol(conf: &str, uuid: &str, fstab: Option<&str>) -> Option<String> {
    // Um `root=` que não é `UUID=` deste filesystem (`PARTUUID=`, `/dev/…`, o
    // UUID de outro disco) é de outro sistema. Sem `root=`, a entrada fica.
    let ours = |cmdline: &str| {
        cmdline
            .split_whitespace()
            .filter_map(|arg| arg.strip_prefix("root="))
            .all(|root| root.strip_prefix("UUID=").is_some_and(|u| u.eq_ignore_ascii_case(uuid)))
    };
    let candidates: Vec<String> = conf
        .lines()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once(':')?;
            let key = key.trim();
            (key.eq_ignore_ascii_case("cmdline") || key.eq_ignore_ascii_case("kernel_cmdline")).then_some(value)
        })
        .filter(|cmdline| ours(cmdline))
        .flat_map(|cmdline| cmdline.split_whitespace())
        .filter_map(|arg| arg.strip_prefix("rootflags="))
        .flat_map(|flags| flags.split(','))
        .filter_map(|flag| flag.strip_prefix("subvol="))
        .filter(|subvol| !subvol.contains("snapshots"))
        .map(normalize_subvol)
        .collect();
    let preferred = fstab.and_then(|f| candidates.iter().find(|c| c.as_str() == f).cloned());
    preferred.or_else(|| candidates.into_iter().next())
}

/// O que a conferência do `limine.conf` achou: quantos arquivos com hash
/// registrado foram conferidos, quais não batem e quais o `limine.conf` cita
/// mas não existem (caminhos sob o /boot, sem a pasta do machine-id).
#[derive(Debug, PartialEq)]
pub struct HashReport {
    pub checked: usize,
    pub mismatched: Vec<String>,
    pub missing: Vec<String>,
}

/// Verifica que cada entrada do limine.conf com hash registrado bate com o
/// BLAKE2B do arquivo referenciado — o mesmo check que o Limine faz no boot.
fn limine_hashes_match(boot: &Path) -> Result<bool> {
    Ok(limine_hash_report(boot)?.is_none_or(|report| report.mismatched.is_empty()))
}

/// Confere o /boot no fim de uma transação do pacman (`snapg boot-check`),
/// com o mutex do limine: os hooks dele podem estar reescrevendo o
/// `limine.conf`. `None`: sem `limine.conf`, nada a conferir.
pub fn check_after_transaction() -> Result<Option<HashReport>> {
    let _limine = match lock_limine_mutex() {
        Err(e) if e.is::<LimineBusy>() => bail!(
            "boot não conferido: outro processo segura a trava do Limine há mais de 30 s\n\
             rode snapg doctor antes de reiniciar"
        ),
        other => other?,
    };
    limine_hash_report(Path::new("/boot"))
}

/// Só confere hash nas linhas que têm `#hash`: hash ausente não é validado
/// pelo Limine. Um arquivo citado que não existe vai para `missing` (o gate do
/// sync o ignora: lá o scan de kernels já pega). O mesmo arquivo em várias
/// entradas (os snapshots do limine-snapper-sync repetem o initramfs) é lido
/// uma vez e aparece uma vez.
fn limine_hash_report(boot: &Path) -> Result<Option<HashReport>> {
    let path = limine_conf_path(boot);
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(&path).with_context(|| format!("ler {}", path.display()))?;
    let mut current_protocol = String::new();
    let mut hashes: HashMap<PathBuf, String> = HashMap::new();
    let mut mismatched: Vec<PathBuf> = Vec::new();
    let mut missing: Vec<PathBuf> = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(proto) = trimmed.strip_prefix("protocol:") {
            current_protocol = proto.trim().to_lowercase();
        } else if trimmed.starts_with('/') {
            current_protocol.clear();
        }

        // Ignora entradas EFI da verificação de hash do kernel
        if current_protocol == "efi" {
            continue;
        }

        let Some(boot_path) = limine_boot_path_from_line(boot, line) else {
            continue;
        };
        if !boot_path.exists() {
            if !missing.contains(&boot_path) {
                missing.push(boot_path);
            }
            continue;
        }
        let Some(recorded) = limine_recorded_hash(line) else {
            continue;
        };
        let actual = match hashes.get(&boot_path) {
            Some(hash) => hash.clone(),
            None => {
                let hash = blake2b_hex(&boot_path)?;
                hashes.insert(boot_path.clone(), hash.clone());
                hash
            }
        };
        if actual != recorded && !mismatched.contains(&boot_path) {
            mismatched.push(boot_path);
        }
    }
    let labels = |paths: Vec<PathBuf>| boot_file_labels(boot, &paths);
    Ok(Some(HashReport { checked: hashes.len(), mismatched: labels(mismatched), missing: labels(missing) }))
}

/// Rótulos dos arquivos, sem a pasta do machine-id; dois que ficariam iguais
/// (duas instalações no mesmo ESP) mantêm o caminho inteiro, para o aviso
/// dizer qual é qual.
fn boot_file_labels(boot: &Path, paths: &[PathBuf]) -> Vec<String> {
    let short: Vec<String> = paths.iter().map(|p| boot_file_label(boot, p)).collect();
    paths
        .iter()
        .zip(&short)
        .map(|(path, label)| {
            if short.iter().filter(|other| *other == label).count() == 1 {
                return label.clone();
            }
            path.strip_prefix(boot).unwrap_or(path).display().to_string()
        })
        .collect()
}

/// `0262…3042/linux-cachyos/initramfs` → `linux-cachyos/initramfs`: a pasta do
/// machine-id não diz nada a quem lê.
fn boot_file_label(boot: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(boot).unwrap_or(path);
    let mut parts = relative.components();
    let first = parts.clone().next().map(|c| c.as_os_str().to_string_lossy().into_owned());
    let machine_id = first.is_some_and(|f| f.len() == 32 && f.bytes().all(|b| b.is_ascii_hexdigit()));
    if machine_id {
        parts.next();
    }
    parts.as_path().display().to_string()
}

/// Hash registrado após o `#` numa linha de path do limine.conf, se houver. A URI
/// `boot():/...` não contém `#`, então o último `#` separa o hash. Linha sem `#`
/// ou com hash vazio → `None` (nada registrado para validar).
fn limine_recorded_hash(line: &str) -> Option<&str> {
    let (_, hash) = line.rsplit_once('#')?;
    let hash = hash.trim();
    if hash.is_empty() {
        return None;
    }
    Some(hash)
}

fn refresh_limine_hash_for_line(boot: &Path, line: &str) -> Result<String> {
    let Some(boot_path) = limine_boot_path_from_line(boot, line) else {
        return Ok(line.to_string());
    };
    if !boot_path.exists() {
        return Ok(line.to_string());
    }

    let hash = blake2b_hex(&boot_path)?;
    let Some(hash_pos) = line.find('#') else {
        return Ok(format!("{}#{hash}", line.trim_end()));
    };
    Ok(format!("{}#{hash}", line[..hash_pos].trim_end()))
}

fn limine_boot_path_from_line(boot: &Path, line: &str) -> Option<PathBuf> {
    let trimmed = line.trim_start();
    let (key, value) = trimmed.split_once(':')?;
    let key = key.trim();
    if !matches!(key, "path" | "kernel_path" | "module_path" | "image_path") {
        return None;
    }

    let uri = value.trim();
    let uri_without_hash = uri.split_once('#').map(|(uri, _)| uri).unwrap_or(uri);
    let boot_relative = uri_without_hash.strip_prefix("boot():/")?;
    if boot_relative.contains(char::is_whitespace) {
        return None;
    }
    Some(boot.join(boot_relative))
}

fn blake2b_hex(path: &Path) -> Result<String> {
    let out = crate::proc::command("b2sum")
        .arg(path)
        .output()
        .with_context(|| format!("calcular BLAKE2B de {}", path.display()))?;
    if !out.status.success() {
        bail!(
            "b2sum {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .next()
        .map(String::from)
        .context("b2sum não retornou hash")
}

#[cfg(test)]
mod tests {
    use super::{
        boot_backup_remnant, boot_mountpoint_in, classify_boot_file, clean_mkinitcpio_line,
        fstab_declares_vfat_boot, kernel_label, limine_boot_path_from_line, limine_recorded_hash,
        parse_fstab_root_subvol, subvols_diverge,
    };
    use std::path::Path;

    #[test]
    fn clean_mkinitcpio_line_strips_markers_and_indent() {
        // Passos maiores e sub-passos devem virar texto no mesmo alinhamento.
        assert_eq!(
            clean_mkinitcpio_line("==> Starting build: '7.0'"),
            "Starting build: '7.0'"
        );
        assert_eq!(
            clean_mkinitcpio_line("  -> Running build hook: [base]"),
            "Running build hook: [base]"
        );
        // Linha sem marcador continua intacta (só sem espaços nas pontas).
        assert_eq!(clean_mkinitcpio_line("  pronto  "), "pronto");
    }

    #[test]
    fn kernel_label_lists_module_dirs() {
        let base = std::env::temp_dir().join(format!("snapg_kver_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // sem usr/lib/modules → "?"
        std::fs::create_dir_all(&base).unwrap();
        assert_eq!(kernel_label(&base), "?");
        // com um kver
        std::fs::create_dir_all(base.join("usr/lib/modules/7.0.3-1-cachyos")).unwrap();
        assert_eq!(kernel_label(&base), "7.0.3-1-cachyos");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn limine_recorded_hash_extracts_only_present_hashes() {
        // Linha de path com hash: pega o que vem após o último '#', sem espaços.
        assert_eq!(
            limine_recorded_hash("    kernel_path: boot():/vmlinuz-linux#abc123 "),
            Some("abc123")
        );
        // Sem '#' → nada registrado pra validar.
        assert_eq!(limine_recorded_hash("    kernel_path: boot():/vmlinuz-linux"), None);
        // Hash vazio após '#' → None (não trata "" como hash).
        assert_eq!(limine_recorded_hash("    kernel_path: boot():/vmlinuz#"), None);
        assert_eq!(limine_recorded_hash("    kernel_path: boot():/vmlinuz#   "), None);
    }

    #[test]
    fn parses_fstab_root_subvol() {
        let fstab = "# /etc/fstab\n\
             UUID=aaa\t/\tbtrfs\tsubvol=/@,defaults,noatime,compress=zstd:1\t0 0\n\
             UUID=bbb /boot vfat defaults 0 2\n";
        assert_eq!(parse_fstab_root_subvol(fstab).as_deref(), Some("/@"));
        // entrada "/" sem subvol= (root direto em partição) → None
        assert_eq!(parse_fstab_root_subvol("UUID=aaa / btrfs defaults 0 0\n"), None);
        // sem entrada "/" → None (não confundir com /home)
        assert_eq!(
            parse_fstab_root_subvol("UUID=bbb /home btrfs subvol=/@home 0 0\n"),
            None
        );
    }

    #[test]
    fn detects_subvol_divergence() {
        // boot normal: / é o subvol padrão
        assert!(!subvols_diverge("/@", "/@"));
        // resgate: snapshot montado em /
        assert!(subvols_diverge("/@/.snapshots/660/snapshot", "/@"));
        // normalização tolera a "/" inicial divergente
        assert!(!subvols_diverge("@", "/@"));
        assert!(!subvols_diverge("/@", "@/"));
    }

    #[test]
    fn boot_mountpoint_relative_to_root() {
        assert_eq!(boot_mountpoint_in(Path::new("/"), Path::new("/boot")), "/boot");
        assert_eq!(
            boot_mountpoint_in(Path::new("/mnt"), Path::new("/mnt/boot")),
            "/boot"
        );
    }

    #[test]
    fn fstab_vfat_boot_detection() {
        let base = std::env::temp_dir().join(format!("snapg_fstab_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("etc")).unwrap();
        let boot = base.join("boot");

        // Sem fstab: não dá pra afirmar nada → false (mantém caminho atual).
        assert!(!fstab_declares_vfat_boot(&base, &boot));

        // /boot declarado vfat → true (comentários e outras linhas ignorados).
        std::fs::write(
            base.join("etc/fstab"),
            "# /etc/fstab\nUUID=aaa\t/\tbtrfs\tsubvol=/@\t0 0\nUUID=bbb  /boot  vfat  defaults  0 2\n",
        )
        .unwrap();
        assert!(fstab_declares_vfat_boot(&base, &boot));

        // /boot em btrfs (boot dentro do snapshot) → false.
        std::fs::write(base.join("etc/fstab"), "UUID=bbb /boot btrfs defaults 0 0\n").unwrap();
        assert!(!fstab_declares_vfat_boot(&base, &boot));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_remnant_reflects_dir_presence() {
        let base = std::env::temp_dir().join(format!("snapg_test_boot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        assert!(!boot_backup_remnant(&base));
        std::fs::create_dir_all(base.join(".snapg_boot_backup")).unwrap();
        assert!(boot_backup_remnant(&base));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_limine_kernel_path() {
        let line = "  path: boot():/linux-cachyos/vmlinuz-linux-cachyos#deadbeef";
        assert_eq!(
            limine_boot_path_from_line(Path::new("/boot"), line).as_deref(),
            Some(Path::new("/boot/linux-cachyos/vmlinuz-linux-cachyos"))
        );
    }

    #[test]
    fn parses_limine_module_path() {
        let line = "  module_path: boot():/linux-cachyos/initramfs-linux-cachyos#cafebabe";
        assert_eq!(
            limine_boot_path_from_line(Path::new("/boot"), line).as_deref(),
            Some(Path::new("/boot/linux-cachyos/initramfs-linux-cachyos"))
        );
    }

    #[test]
    fn keeps_non_boot_path_lines_unchanged() {
        let line = "  cmdline: quiet rw rootflags=subvol=/@";
        assert_eq!(limine_boot_path_from_line(Path::new("/boot"), line), None);
    }

    #[test]
    fn classifies_vmlinuz() {
        assert_eq!(
            classify_boot_file("vmlinuz-linux-cachyos"),
            Some(("linux-cachyos", true))
        );
    }

    #[test]
    fn classifies_initramfs_plain() {
        assert_eq!(
            classify_boot_file("initramfs-linux-cachyos"),
            Some(("linux-cachyos", false))
        );
    }

    #[test]
    fn classifies_initramfs_with_img_ext() {
        assert_eq!(
            classify_boot_file("initramfs-linux-cachyos.img"),
            Some(("linux-cachyos", false))
        );
    }

    #[test]
    fn skips_fallback_initramfs() {
        assert_eq!(
            classify_boot_file("initramfs-linux-cachyos-fallback.img"),
            None
        );
    }

    #[test]
    fn ignores_unrelated_files() {
        assert_eq!(classify_boot_file("intel-ucode.img"), None);
        assert_eq!(classify_boot_file("limine.conf"), None);
        assert_eq!(classify_boot_file("limine-splash.png"), None);
    }

    #[test]
    fn scan_bls_dirs_discovers_machine_id_kernels() {
        use super::scan_bls_dirs;
        let base = std::env::temp_dir().join(format!("snapg_test_bls_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let kdir = base.join("0262533c4ca04359a5f379b8e3f83042/linux-cachyos");
        std::fs::create_dir_all(&kdir).unwrap();
        std::fs::write(kdir.join("vmlinuz"), "vmlinuz").unwrap();
        std::fs::write(kdir.join("initramfs"), "initramfs").unwrap();

        // Cria pasta de histórico que deve ser ignorada
        let hdir = base.join("0262533c4ca04359a5f379b8e3f83042/limine_history");
        std::fs::create_dir_all(&hdir).unwrap();
        std::fs::write(hdir.join("vmlinuz"), "vmlinuz").unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_bls_dirs(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let g = groups.get("linux-cachyos").expect("linux-cachyos");
        assert_eq!(g.vmlinuz_paths, vec![kdir.join("vmlinuz")]);
        assert_eq!(g.initramfs_paths, vec![kdir.join("initramfs")]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_flat_boot_dir_only_scans_root_level() {
        use super::scan_flat_boot_dir;
        let base = std::env::temp_dir().join(format!("snapg_test_flat_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("vmlinuz-linux"), "vmlinuz").unwrap();
        std::fs::write(base.join("initramfs-linux.img"), "initramfs").unwrap();

        // Cria pasta Windows com arquivos que não devem ser tocados
        let win_dir = base.join("EFI/Microsoft/Boot");
        std::fs::create_dir_all(&win_dir).unwrap();
        std::fs::write(win_dir.join("bootmgfw.efi"), "win").unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_flat_boot_dir(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let g = groups.get("linux").expect("linux");
        assert_eq!(g.vmlinuz_paths, vec![base.join("vmlinuz-linux")]);
        assert_eq!(g.initramfs_paths, vec![base.join("initramfs-linux.img")]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_uki_dir_discovers_only_linux_ukis() {
        use super::scan_uki_dir;
        let base = std::env::temp_dir().join(format!("snapg_test_uki_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let uki_dir = base.join("EFI/Linux");
        std::fs::create_dir_all(&uki_dir).unwrap();
        std::fs::write(uki_dir.join("0262533c4ca04359a5f379b8e3f83042_linux-cachyos.efi"), "uki").unwrap();
        std::fs::write(uki_dir.join("linux-cachyos-fallback.efi"), "fallback").unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_uki_dir(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let g = groups.get("linux-cachyos").expect("linux-cachyos");
        assert_eq!(g.vmlinuz_paths.len(), 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_limine_conf_extracts_active_entries_and_skips_windows_and_snapshots() {
        use super::scan_limine_conf;
        let base = std::env::temp_dir().join(format!("snapg_test_limine_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("0262533c4ca04359a5f379b8e3f83042/linux-cachyos")).unwrap();
        std::fs::write(base.join("0262533c4ca04359a5f379b8e3f83042/linux-cachyos/vmlinuz-linux-cachyos"), "vmlinuz").unwrap();
        std::fs::write(base.join("0262533c4ca04359a5f379b8e3f83042/linux-cachyos/initramfs-linux-cachyos"), "initramfs").unwrap();
        std::fs::create_dir_all(base.join("EFI/Microsoft/Boot")).unwrap();
        std::fs::write(base.join("EFI/Microsoft/Boot/bootmgfw.efi"), "win").unwrap();

        let limine_conf_content = "\
/+CachyOS
  //linux-cachyos
  comment: Kernel version: 7.0.1-1-cachyos
  comment: kernel-id=linux-cachyos 
  protocol: linux
  module_path: boot():/0262533c4ca04359a5f379b8e3f83042/linux-cachyos/initramfs-linux-cachyos#cabfa235
  path: boot():/0262533c4ca04359a5f379b8e3f83042/linux-cachyos/vmlinuz-linux-cachyos#daada949
  cmdline: quiet rootflags=subvol=/@

     //Snapshots
     ///287 │ 2026-04-30 20:49:34
     path: boot():/0262533c4ca04359a5f379b8e3f83042/limine_history/vmlinuz_snap#1234

/Windows
  protocol: efi
  path: boot():/EFI/Microsoft/Boot/bootmgfw.efi
";
        std::fs::write(base.join("limine.conf"), limine_conf_content).unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_limine_conf(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let cachy_group = groups.get("linux-cachyos").expect("grupo linux-cachyos deve existir");
        assert_eq!(cachy_group.vmlinuz_paths.len(), 1);
        assert_eq!(cachy_group.initramfs_paths.len(), 1);
        assert!(!groups.contains_key("Windows"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_limine_conf_ignores_chainload_in_any_key_order_or_alias() {
        use super::scan_limine_conf;
        let base = std::env::temp_dir().join(format!("snapg_test_limine_chain_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("EFI/Microsoft/Boot")).unwrap();
        std::fs::write(base.join("EFI/Microsoft/Boot/bootmgfw.efi"), "win").unwrap();
        std::fs::write(base.join("vmlinuz-linux"), "vmlinuz").unwrap();
        std::fs::write(base.join("initramfs-linux.img"), "initramfs").unwrap();

        // Chave antes do protocolo, alias de chainload, entrada sem protocolo e
        // uma entrada linux com o protocolo por último.
        let conf = "\
/Windows
  image_path: boot():/EFI/Microsoft/Boot/bootmgfw.efi
  protocol: efi

/Windows antigo
  protocol: efi_chainload
  image_path: boot():/EFI/Microsoft/Boot/bootmgfw.efi
  path: boot():/EFI/Microsoft/Boot/bootmgfw.efi

/Sem protocolo
  module_path: boot():/EFI/Microsoft/Boot/bootmgfw.efi

/+Arch
  //linux
  module_path: boot():/initramfs-linux.img
  kernel_path: boot():/vmlinuz-linux
  protocol: linux
";
        std::fs::write(base.join("limine.conf"), conf).unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_limine_conf(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let g = groups.get("linux").expect("linux");
        assert_eq!(g.vmlinuz_paths, vec![base.join("vmlinuz-linux")]);
        assert_eq!(g.initramfs_paths, vec![base.join("initramfs-linux.img")]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_limine_conf_names_by_file_and_skips_ucode_and_fallback() {
        use super::scan_limine_conf;
        let base = std::env::temp_dir().join(format!("snapg_test_limine_flat_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // limine.conf fora da raiz da partição.
        std::fs::create_dir_all(base.join("EFI/limine")).unwrap();
        for f in ["vmlinuz-linux", "initramfs-linux.img", "initramfs-linux-fallback.img", "amd-ucode.img"] {
            std::fs::write(base.join(f), f).unwrap();
        }
        let conf = "\
/Arch Linux
  protocol: linux
  kernel_path: boot():/vmlinuz-linux
  module_path: boot():/amd-ucode.img
  module_path: boot():/initramfs-linux.img

/Arch Linux (fallback)
  protocol: linux
  kernel_path: boot():/vmlinuz-linux
  module_path: boot():/initramfs-linux-fallback.img
";
        std::fs::write(base.join("EFI/limine/limine.conf"), conf).unwrap();

        let mut groups = std::collections::HashMap::new();
        scan_limine_conf(&base, &mut groups).unwrap();

        assert_eq!(groups.len(), 1);
        let g = groups.get("linux").expect("nome vem do arquivo, não do título");
        assert_eq!(g.vmlinuz_paths, vec![base.join("vmlinuz-linux")]);
        // Principal e fallback são regenerados; o microcode fica de fora.
        assert_eq!(
            g.initramfs_paths,
            vec![base.join("initramfs-linux.img"), base.join("initramfs-linux-fallback.img")]
        );
        assert!(super::is_fallback_image(&g.initramfs_paths[1]));
        assert!(!super::is_fallback_image(&g.initramfs_paths[0]));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn limine_conf_path_prefers_root_and_falls_back_to_it() {
        use super::limine_conf_path;
        let base = std::env::temp_dir().join(format!("snapg_test_limine_path_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("limine")).unwrap();

        assert_eq!(limine_conf_path(&base), base.join("limine.conf"));
        std::fs::write(base.join("limine/limine.conf"), "").unwrap();
        assert_eq!(limine_conf_path(&base), base.join("limine/limine.conf"));
        std::fs::write(base.join("limine.conf"), "").unwrap();
        assert_eq!(limine_conf_path(&base), base.join("limine.conf"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// PE mínimo com uma única seção de nome `section`.
    fn fake_pe(section: &[u8]) -> Vec<u8> {
        let mut pe = vec![0u8; 0x40];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3c] = 0x40;
        pe.extend_from_slice(b"PE\0\0");
        let mut coff = [0u8; 20];
        coff[2] = 1; // NumberOfSections
        pe.extend_from_slice(&coff);
        let mut entry = [0u8; 40];
        entry[..section.len()].copy_from_slice(section);
        pe.extend_from_slice(&entry);
        pe
    }

    #[test]
    fn pe_section_lookup_tells_uki_from_other_efi_binaries() {
        use super::pe_has_section;
        assert!(pe_has_section(&fake_pe(b".linux"), b".linux"));
        assert!(!pe_has_section(&fake_pe(b".text"), b".linux"));
        assert!(!pe_has_section(b"uki", b".linux"));
        assert!(!pe_has_section(&fake_pe(b".linux")[..0x50], b".linux")); // truncado
    }

    #[test]
    fn find_uki_sees_targets_and_real_ukis_under_any_name() {
        use super::{KernelGroup, find_uki};
        let base = std::env::temp_dir().join(format!("snapg_test_find_uki_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("EFI/Linux")).unwrap();
        std::fs::create_dir_all(base.join("EFI/Microsoft/Boot")).unwrap();
        std::fs::write(base.join("EFI/Microsoft/Boot/bootmgfw.efi"), fake_pe(b".text")).unwrap();
        std::fs::write(base.join("limine.conf"), "/Windows\n  protocol: efi\n  path: boot():/EFI/Microsoft/Boot/bootmgfw.efi\n").unwrap();
        let plain = KernelGroup {
            kernel_name: "linux".to_string(),
            vmlinuz_paths: vec![base.join("vmlinuz-linux")],
            initramfs_paths: Vec::new(),
        };

        // Só Windows em chainload e um .efi qualquer em EFI/Linux: não é UKI.
        std::fs::write(base.join("EFI/Linux/sobra.efi"), "nada").unwrap();
        assert_eq!(find_uki(&base, std::slice::from_ref(&plain)), None);

        // UKI com nome fora do padrão do scan, em EFI/Linux.
        std::fs::write(base.join("EFI/Linux/arch-linux.efi"), fake_pe(b".linux")).unwrap();
        assert_eq!(
            find_uki(&base, std::slice::from_ref(&plain)),
            Some(base.join("EFI/Linux/arch-linux.efi"))
        );
        std::fs::remove_file(base.join("EFI/Linux/arch-linux.efi")).unwrap();

        // UKI em outro diretório, em chainload pelo limine.conf.
        std::fs::create_dir_all(base.join("EFI/arch")).unwrap();
        std::fs::write(base.join("EFI/arch/uki.efi"), fake_pe(b".linux")).unwrap();
        std::fs::write(base.join("limine.conf"), "/Arch\n  protocol: efi\n  path: boot():/EFI/arch/uki.efi\n").unwrap();
        assert_eq!(find_uki(&base, std::slice::from_ref(&plain)), Some(base.join("EFI/arch/uki.efi")));

        // Um .efi entre os alvos de vmlinuz é recusado sem olhar o conteúdo.
        let target = KernelGroup {
            kernel_name: "linux-cachyos".to_string(),
            vmlinuz_paths: vec![base.join("EFI/Linux/id_linux-cachyos.efi")],
            initramfs_paths: Vec::new(),
        };
        assert_eq!(find_uki(&base, &[target]), Some(base.join("EFI/Linux/id_linux-cachyos.efi")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_atomic_replaces_dest_and_leaves_no_temp() {
        use super::copy_atomic;
        let base = std::env::temp_dir().join(format!("snapg_test_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("src"), "novo").unwrap();
        std::fs::write(base.join("vmlinuz-linux"), "velho").unwrap();

        copy_atomic(&base.join("src"), &base.join("vmlinuz-linux")).unwrap();
        assert_eq!(std::fs::read_to_string(base.join("vmlinuz-linux")).unwrap(), "novo");

        // Origem ausente: destino intacto e nenhum temporário sobrando.
        assert!(copy_atomic(&base.join("ausente"), &base.join("vmlinuz-linux")).is_err());
        assert_eq!(std::fs::read_to_string(base.join("vmlinuz-linux")).unwrap(), "novo");
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_is_only_visible_once_complete() {
        use super::backup_boot_files;
        let base = std::env::temp_dir().join(format!("snapg_test_backup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("vmlinuz-linux"), "vmlinuz").unwrap();

        // Falha no meio (arquivo ausente): nada pode sobrar no nome final.
        let files = [base.join("vmlinuz-linux"), base.join("ausente")];
        assert!(backup_boot_files(&base, &files, |_| {}).is_err());
        assert!(!boot_backup_remnant(&base));

        backup_boot_files(&base, &files[..1], |_| {}).unwrap();
        assert!(boot_backup_remnant(&base));
        assert_eq!(
            std::fs::read_to_string(base.join(".snapg_boot_backup/vmlinuz-linux")).unwrap(),
            "vmlinuz"
        );
        assert!(!base.join(".snapg_boot_backup.tmp").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn refresh_limine_boot_hashes_preserves_clean_windows_entry() {
        use super::refresh_limine_boot_hashes;
        let base = std::env::temp_dir().join(format!("snapg_test_limine_hash_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("kernel")).unwrap();
        std::fs::write(base.join("kernel/vmlinuz"), "kernel_bytes").unwrap();
        std::fs::create_dir_all(base.join("EFI/Microsoft/Boot")).unwrap();
        std::fs::write(base.join("EFI/Microsoft/Boot/bootmgfw.efi"), "win_bytes").unwrap();

        let limine_conf_content = "\
/+CachyOS
  protocol: linux
  path: boot():/kernel/vmlinuz

/Windows
  protocol: efi
  path: boot():/EFI/Microsoft/Boot/bootmgfw.efi
";
        std::fs::write(base.join("limine.conf"), limine_conf_content).unwrap();
        refresh_limine_boot_hashes(&base).unwrap();

        let updated = std::fs::read_to_string(base.join("limine.conf")).unwrap();
        // O Linux deve receber hash, mas o Windows NÃO pode receber hash
        assert!(updated.contains("path: boot():/kernel/vmlinuz#"));
        assert!(updated.contains("path: boot():/EFI/Microsoft/Boot/bootmgfw.efi\n") || updated.ends_with("path: boot():/EFI/Microsoft/Boot/bootmgfw.efi"));
        assert!(!updated.contains("bootmgfw.efi#"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hash_report_names_each_bad_file_once() {
        use super::{HashReport, limine_hash_report, refresh_limine_boot_hashes};
        let base = std::env::temp_dir().join(format!("snapg_test_hash_report_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let entry = base.join("0262533c4ca04359a5f379b8e3f83042/linux-cachyos");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("vmlinuz"), "kernel").unwrap();
        std::fs::write(entry.join("initramfs"), "initramfs").unwrap();
        // A entrada de snapshot repete o mesmo initramfs.
        let conf = "\
/+CachyOS
  protocol: linux
  path: boot():/0262533c4ca04359a5f379b8e3f83042/linux-cachyos/vmlinuz
  module_path: boot():/0262533c4ca04359a5f379b8e3f83042/linux-cachyos/initramfs
//Snapshot 1
  protocol: linux
  module_path: boot():/0262533c4ca04359a5f379b8e3f83042/linux-cachyos/initramfs
";
        std::fs::write(base.join("limine.conf"), conf).unwrap();
        refresh_limine_boot_hashes(&base).unwrap();
        assert_eq!(limine_hash_report(&base).unwrap(), Some(HashReport { checked: 2, mismatched: vec![], missing: vec![] }));

        // Um initramfs regenerado sem o limine.conf acompanhar.
        std::fs::write(entry.join("initramfs"), "initramfs novo").unwrap();
        assert_eq!(
            limine_hash_report(&base).unwrap(),
            Some(HashReport { checked: 2, mismatched: vec!["linux-cachyos/initramfs".to_string()], missing: vec![] })
        );

        // O kernel sumiu e o limine.conf ainda aponta para ele.
        std::fs::remove_file(entry.join("vmlinuz")).unwrap();
        assert_eq!(
            limine_hash_report(&base).unwrap(),
            Some(HashReport {
                checked: 1,
                mismatched: vec!["linux-cachyos/initramfs".to_string()],
                missing: vec!["linux-cachyos/vmlinuz".to_string()],
            })
        );

        std::fs::remove_file(base.join("limine.conf")).unwrap();
        assert_eq!(limine_hash_report(&base).unwrap(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn same_label_in_two_machine_ids_counts_twice() {
        use super::{HashReport, limine_hash_report};
        let base = std::env::temp_dir().join(format!("snapg_test_hash_mids_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let conf: String = ["0262533c4ca04359a5f379b8e3f83042", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
            .iter()
            .map(|mid| {
                let dir = base.join(mid).join("linux-cachyos");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("initramfs"), mid).unwrap();
                format!("/+{mid}\n  protocol: linux\n  module_path: boot():/{mid}/linux-cachyos/initramfs#00\n")
            })
            .collect();
        std::fs::write(base.join("limine.conf"), conf).unwrap();
        let report = limine_hash_report(&base).unwrap().unwrap();
        // Iguais sem o machine-id: o caminho inteiro diz qual é qual.
        let mismatched = vec![
            "0262533c4ca04359a5f379b8e3f83042/linux-cachyos/initramfs".to_string(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/linux-cachyos/initramfs".to_string(),
        ];
        assert_eq!(report, HashReport { checked: 2, mismatched, missing: vec![] });
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn boot_hook_triggers_cover_the_pending_ones() {
        // Tudo que faz o pending-check barrar a transação reescreve o /boot:
        // a conferência do boot tem de rodar nos mesmos casos.
        let targets = |hook: &str| -> Vec<String> {
            hook.lines().filter_map(|l| l.strip_prefix("Target = ")).map(str::to_string).collect()
        };
        let boot = targets(include_str!("../pacman/zz-snapgroup-boot.hook"));
        for target in targets(include_str!("../pacman/00-snapgroup-pending.hook")) {
            assert!(boot.contains(&target), "zz-snapgroup-boot.hook sem o gatilho {target}");
        }
    }

    #[test]
    fn the_root_subvol_comes_from_this_systems_main_entry() {
        use super::limine_root_subvol;
        let conf = "\
/+CachyOS
  //linux-cachyos
  cmdline: quiet rw rootflags=subvol=/@ root=UUID=28b7
     //Snapshots
     ///1628
     cmdline: quiet rw rootflags=subvol=/@/.snapshots/1628/snapshot root=UUID=28b7
";
        assert_eq!(limine_root_subvol(conf, "28b7", Some("@")).as_deref(), Some("@"));
        // Dual boot: a entrada de outro sistema vem antes e monta outro fs.
        let dual = "cmdline: rw rootflags=subvol=@arch root=UUID=aaaa\ncmdline: rw rootflags=subvol=@ root=UUID=28b7\n";
        assert_eq!(limine_root_subvol(dual, "28b7", None).as_deref(), Some("@"));
        // Snapshots em @snapshots, listados primeiro; opções antes do subvol.
        let flat = "cmdline: rootflags=subvol=@snapshots/9/snapshot\ncmdline: rootflags=compress=zstd,subvol=@root rw\n";
        assert_eq!(limine_root_subvol(flat, "28b7", None).as_deref(), Some("@root"));
        // Duas entradas deste fs: vale a que o fstab também declara.
        let two = "cmdline: rootflags=subvol=@old\ncmdline: rootflags=subvol=@\n";
        assert_eq!(limine_root_subvol(two, "28b7", Some("@")).as_deref(), Some("@"));
        assert_eq!(limine_root_subvol("cmdline: quiet root=/dev/sda2\n", "28b7", None), None);
        // O alias antigo do Limine.
        let alias = "KERNEL_CMDLINE: x\n  kernel_cmdline: rw rootflags=subvol=@ root=UUID=28b7\n";
        assert_eq!(limine_root_subvol(alias, "28b7", None).as_deref(), Some("@"));
        // Outro sistema com root= que não é UUID, listado antes.
        let partuuid = "cmdline: rw rootflags=subvol=@arch root=PARTUUID=1234\ncmdline: rw rootflags=subvol=@ root=UUID=28b7\n";
        assert_eq!(limine_root_subvol(partuuid, "28b7", None).as_deref(), Some("@"));
        // Chave e UUID em maiúsculas.
        let upper = "CMDLINE: rw rootflags=subvol=@ root=UUID=28B7\n";
        assert_eq!(limine_root_subvol(upper, "28b7", None).as_deref(), Some("@"));
    }

    #[test]
    fn a_root_that_is_gone_blocks_the_reboot() {
        use super::check_root_against_boot;
        let base = std::env::temp_dir().join(format!("snapg_test_reboot_{}", std::process::id()));
        let check = check_root_against_boot(&base.join("@"), "@", &base).unwrap();
        assert_eq!(check.blocks.len(), 1);
        assert!(check.blocks[0].problem.contains("não existe"));
    }

    #[test]
    fn the_kernel_version_comes_from_the_bzimage_header() {
        use super::vmlinuz_version;
        let mut image = vec![0u8; 0x1000];
        image[0x202..0x206].copy_from_slice(b"HdrS");
        let at: u16 = 0x500;
        image[0x20E..0x210].copy_from_slice(&at.to_le_bytes());
        let text = b"7.3.4-1-cachyos (linux@cachyos) #1 SMP PREEMPT_DYNAMIC\0";
        image[0x700..0x700 + text.len()].copy_from_slice(text);
        assert_eq!(vmlinuz_version(&image).as_deref(), Some("7.3.4-1-cachyos"));
        image[0x202] = b'X';
        assert_eq!(vmlinuz_version(&image), None);
        assert_eq!(vmlinuz_version(b"curto"), None);
    }

    #[test]
    #[ignore = "precisa de root: confere o boot do sistema real, como antes de um reboot"]
    fn this_system_can_reboot() {
        let check = super::check_before_reboot().unwrap();
        assert!(check.blocks.is_empty(), "{check:?}");
        // E a versão do kernel do /boot sai do próprio vmlinuz.
        assert_ne!(super::boot_vmlinuz_versions(std::path::Path::new("/boot")), "?");
    }
}
