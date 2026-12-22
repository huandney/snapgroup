use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Monta o subvolume top-level (subvolid=5) num path temporário.
/// Necessário pra criar/renomear subvolumes irmãos como @, @home — operações
/// que exigem acesso ao top-level, não às mounts individuais.
pub fn mount_toplevel(uuid: &str, target: &Path) -> Result<()> {
    create_private_mount_dir(target).context("criar diretório de mount")?;
    // nosuid/nodev: o top-level expõe regret/undo/discard, cópias antigas do
    // root com binários setuid que não devem ser executáveis por este mount.
    let out = crate::proc::command("mount")
        .args(["-o", "subvolid=5,nosuid,nodev", "-U", uuid])
        .arg(target)
        .output()
        .context("mount falhou")?;
    if !out.status.success() {
        bail!(
            "mount toplevel UUID={uuid} -> {}: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    remember_mount(target);
    Ok(())
}

/// Cria o mountpoint com o diretório pai (`/run/snapgroup`) em 0700. Os mounts
/// do snapg dão acesso a subvolumes fora da proteção 0750 do `.snapshots`, e
/// ficam de pé enquanto uma TUI espera — ou para sempre, se o processo morrer.
/// Re-aplica o modo a cada chamada: o pai pode ter sido criado 0755 por uma
/// versão anterior neste mesmo boot.
pub fn create_private_mount_dir(target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(target).with_context(|| format!("criar {}", target.display()))?;
    let parent = target
        .parent()
        .with_context(|| format!("mountpoint sem diretório pai: {}", target.display()))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restringir {}", parent.display()))
}

pub fn umount_toplevel(target: &Path) -> Result<()> {
    let out = crate::proc::command("umount")
        .arg(target)
        .output()
        .context("umount falhou")?;
    if !out.status.success() {
        bail!(
            "umount {}: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    LIVE_MOUNTS.fetch_sub(1, Ordering::SeqCst);
    let _ = fs::remove_dir(target);
    Ok(())
}

// Estado mínimo para o handler de sinal desmontar o top-level. O processo só
// monta um caminho (`/run/snapgroup/<uuid de />`), possivelmente empilhado.
static LIVE_MOUNTS: AtomicUsize = AtomicUsize::new(0);
static LIVE_MOUNT_PATH: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());

fn remember_mount(target: &Path) {
    use std::os::unix::ffi::OsStrExt;
    if LIVE_MOUNT_PATH.load(Ordering::SeqCst).is_null()
        && let Ok(path) = std::ffi::CString::new(target.as_os_str().as_bytes())
    {
        LIVE_MOUNT_PATH.store(path.into_raw(), Ordering::SeqCst);
    }
    LIVE_MOUNTS.fetch_add(1, Ordering::SeqCst);
}

/// Faz Ctrl-C / kill / fechamento do terminal desmontarem o top-level antes
/// de o processo morrer. Sem isto o mount sobrevivia ao snapg até alguém
/// desmontar à mão. Durante a troca de subvolumes o `SignalShield` ignora
/// esses sinais; ao sair de escopo ele devolve este handler.
pub fn unmount_on_termination() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_termination as *const () as libc::sighandler_t) };
    }
}

/// Só syscalls async-signal-safe. Detach lazy: quem ainda usa o mount (um
/// mkinitcpio filho, por exemplo) termina sem segurar o caminho. Depois repõe
/// a ação padrão e re-envia o sinal, para o status de saída ser o de costume.
extern "C" fn on_termination(sig: libc::c_int) {
    let path = LIVE_MOUNT_PATH.load(Ordering::SeqCst);
    if !path.is_null() {
        for _ in 0..LIVE_MOUNTS.load(Ordering::SeqCst) {
            unsafe { libc::umount2(path, libc::MNT_DETACH) };
        }
        unsafe { libc::rmdir(path) };
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

pub fn create_snapshot(source: &Path, dest: &Path) -> Result<()> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "snapshot"])
        .arg(source)
        .arg(dest)
        .output()
        .context("btrfs subvolume snapshot falhou")?;
    if !out.status.success() {
        bail!(
            "snapshot {} -> {}: {}",
            source.display(),
            dest.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

pub fn create_readonly_snapshot(source: &Path, dest: &Path) -> Result<()> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "snapshot", "-r"])
        .arg(source)
        .arg(dest)
        .output()
        .context("btrfs subvolume snapshot -r falhou")?;
    if !out.status.success() {
        bail!(
            "snapshot -r {} -> {}: {}",
            source.display(),
            dest.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

pub fn delete_subvolume(path: &Path) -> Result<()> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "delete"])
        .arg(path)
        .output()
        .context("btrfs subvolume delete falhou")?;
    if !out.status.success() {
        bail!(
            "delete {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Deleta `subvol` (nome relativo ao top-level) junto com subvolumes aninhados
/// VAZIOS dentro dele. Um backup (regret/undo/discard) é a raiz viva até o
/// reboot, e o systemd-tmpfiles recria `/var/lib/machines` e `portables` como
/// subvolumes ali depois de os originais terem sido levados para o novo
/// ativo; o btrfs então recusa deletar o pai ("Directory not empty").
/// Aninhado com conteúdo não é apagado: pode ser dado que ficou para trás —
/// o erro nomeia o caminho e a decisão fica com o usuário.
pub fn delete_subvolume_tree(toplevel: &Path, subvol: &str) -> Result<()> {
    // Checa todos antes de apagar qualquer um: nada some pela metade.
    if let Some(child_path) = nested_with_data(toplevel, subvol)? {
        bail!(
            "{} contém o subvolume {} com dados; mova-o ou apague-o \
             (sudo btrfs subvolume delete) antes de repetir",
            subvol,
            child_path.display()
        );
    }
    for child in nested_subvolumes(toplevel, subvol)? {
        delete_subvolume(&toplevel.join(subvol).join(child))?;
    }
    delete_subvolume(&toplevel.join(subvol))
}

/// Primeiro subvolume aninhado em `subvol` que não está vazio, se houver.
pub fn nested_with_data(toplevel: &Path, subvol: &str) -> Result<Option<std::path::PathBuf>> {
    for child in nested_subvolumes(toplevel, subvol)? {
        let child_path = toplevel.join(subvol).join(child);
        let has_content = fs::read_dir(&child_path)
            .with_context(|| format!("ler {}", child_path.display()))?
            .next()
            .is_some();
        if has_content {
            return Ok(Some(child_path));
        }
    }
    Ok(None)
}

/// Retorna o path top-level-relativo de um subvolume dado qualquer caminho dentro dele.
/// Ex: "/home" -> "@home"; "/home/.snapshots/22/snapshot" -> "@home_snapshots/22/snapshot".
/// A primeira linha de `btrfs subvolume show` é exatamente essa string.
pub fn subvol_relative_path(any_path: &Path) -> Result<String> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "show"])
        .arg(any_path)
        .output()
        .context("btrfs subvolume show falhou")?;
    if !out.status.success() {
        bail!(
            "show {}: {}",
            any_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .next()
        .map(|l| l.trim().to_string())
        .context("output vazio de btrfs subvolume show")
}

/// Subvolumes aninhados diretamente dentro de `subvol` (nome relativo ao
/// top-level montado em `toplevel`), como paths relativos à raiz dele.
/// Ex: para "@" → [".snapshots", "var/lib/machines"]. Só os filhos diretos: o
/// que vive dentro de um aninhado acompanha o pai num rename.
pub fn nested_subvolumes(toplevel: &Path, subvol: &str) -> Result<Vec<std::path::PathBuf>> {
    let path = toplevel.join(subvol);
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "list", "-o"])
        .arg(&path)
        .output()
        .context("btrfs subvolume list falhou")?;
    if !out.status.success() {
        bail!(
            "list -o {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    parse_nested_subvolumes(&String::from_utf8_lossy(&out.stdout), subvol)
}

/// Cada linha é `ID 257 gen 9 top level 256 path @/var/lib/machines`, com o
/// path relativo ao top-level do filesystem.
fn parse_nested_subvolumes(listing: &str, subvol: &str) -> Result<Vec<std::path::PathBuf>> {
    let prefix = format!("{subvol}/");
    let mut nested = Vec::new();
    for line in listing.lines() {
        let Some((_, full)) = line.split_once(" path ") else {
            continue;
        };
        let rel = full
            .strip_prefix(&prefix)
            .with_context(|| format!("subvolume '{full}' fora de '{subvol}' na listagem"))?;
        nested.push(std::path::PathBuf::from(rel));
    }
    Ok(nested)
}

/// Todos os subvolumes do filesystem: `(tree id, path relativo ao top-level)`.
pub fn all_subvolumes(toplevel: &Path) -> Result<Vec<(u64, String)>> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "list"])
        .arg(toplevel)
        .output()
        .context("btrfs subvolume list falhou")?;
    if !out.status.success() {
        bail!("list {}: {}", toplevel.display(), String::from_utf8_lossy(&out.stderr));
    }
    parse_all_subvolumes(&String::from_utf8_lossy(&out.stdout))
}

fn parse_all_subvolumes(listing: &str) -> Result<Vec<(u64, String)>> {
    listing
        .lines()
        .map(|line| {
            let (head, path) = line.split_once(" path ").with_context(|| format!("listagem sem path: '{line}'"))?;
            let id = head.split_whitespace().nth(1).and_then(|id| id.parse().ok());
            Ok((id.with_context(|| format!("listagem sem id: '{line}'"))?, path.to_string()))
        })
        .collect()
}

/// Ids dos subvolumes montados do filesystem de `/`, pelo `subvolid=` das
/// opções. Falha se nem o de `/` aparece: lista vazia diria "nada em uso".
pub fn mounted_subvol_ids() -> Result<Vec<u64>> {
    let content = fs::read_to_string("/proc/self/mountinfo").context("ler /proc/self/mountinfo")?;
    parse_mounted_subvol_ids(&content).context("o subvolume montado em / não aparece em /proc/self/mountinfo")
}

/// O filesystem é o `major:minor` da linha de `/` (a última: a de cima, se há
/// montagens empilhadas), igual em todos os subvolumes dele. O nome do
/// dispositivo não serve: o mesmo disco pode constar como `/dev/root`.
fn parse_mounted_subvol_ids(mountinfo: &str) -> Option<Vec<u64>> {
    let mounts: Vec<(&str, &str, Option<u64>)> = mountinfo
        .lines()
        .filter_map(|line| {
            let (head, tail) = line.split_once(" - ")?;
            let mut head = head.split_whitespace().skip(2);
            let (dev, target) = (head.next()?, head.nth(1)?);
            let mut tail = tail.split_whitespace();
            if tail.next() != Some("btrfs") {
                return None;
            }
            let id = tail.nth(1)?.split(',').find_map(|o| o.strip_prefix("subvolid=")).and_then(|id| id.parse().ok());
            Some((dev, target, id))
        })
        .collect();
    let (root_dev, _, root_id) = mounts.iter().rfind(|(_, target, _)| *target == "/")?;
    (*root_id)?;
    Some(mounts.iter().filter(|(dev, ..)| dev == root_dev).filter_map(|(.., id)| *id).collect())
}

/// Id (tree id) do subvolume que contém `path`, pelo ioctl `INO_LOOKUP`:
/// com `treeid = 0` o kernel devolve a árvore do próprio fd.
pub fn subvol_id(path: &Path) -> Result<u64> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct InoLookupArgs {
        treeid: u64,
        objectid: u64,
        name: [u8; 4080],
    }
    // _IOWR(0x94, 18, struct btrfs_ioctl_ino_lookup_args), 4096 bytes.
    const BTRFS_IOC_INO_LOOKUP: u64 = 0xD000_9412;
    let file = fs::File::open(path).with_context(|| format!("abrir {}", path.display()))?;
    let mut args = InoLookupArgs { treeid: 0, objectid: 256, name: [0; 4080] };
    // SAFETY: args tem o layout que o ioctl espera e vive durante a chamada.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BTRFS_IOC_INO_LOOKUP as _, &mut args) };
    if rc != 0 {
        bail!("INO_LOOKUP {}: {}", path.display(), std::io::Error::last_os_error());
    }
    Ok(args.treeid)
}

/// `subvol_id`, com `None` para o que não existe. Abre uma vez só: conferir
/// antes se existe deixaria uma brecha para quem apaga no meio.
pub fn subvol_id_if_exists(path: &Path) -> Result<Option<u64>> {
    match subvol_id(path) {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Id do filesystem btrfs que contém `path`. Os tree ids só valem dentro dele:
/// dois discos têm os mesmos números. `None` = abriu, e não é btrfs.
pub fn fs_id(path: &Path) -> Result<Option<[u8; 16]>> {
    use std::os::fd::AsRawFd;
    // struct btrfs_ioctl_fs_info_args: 1024 bytes, com o fsid depois de dois u64.
    #[repr(C)]
    struct FsInfoArgs {
        max_id: u64,
        num_devices: u64,
        fsid: [u8; 16],
        rest: [u8; 992],
    }
    // _IOR(0x94, 31, struct btrfs_ioctl_fs_info_args), 1024 bytes.
    const BTRFS_IOC_FS_INFO: u64 = 0x8400_941F;
    let file = fs::File::open(path).with_context(|| format!("abrir {}", path.display()))?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fd aberto; fstatfs preenche a struct quando devolve 0.
    if unsafe { libc::fstatfs(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        bail!("fstatfs {}: {}", path.display(), std::io::Error::last_os_error());
    }
    // SAFETY: inicializado acima.
    if unsafe { st.assume_init() }.f_type != libc::BTRFS_SUPER_MAGIC {
        return Ok(None);
    }
    let mut args = FsInfoArgs { max_id: 0, num_devices: 0, fsid: [0; 16], rest: [0; 992] };
    // SAFETY: args tem o tamanho que o ioctl espera e vive durante a chamada.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BTRFS_IOC_FS_INFO as _, &mut args) };
    if rc != 0 {
        bail!("FS_INFO {}: {}", path.display(), std::io::Error::last_os_error());
    }
    Ok(Some(args.fsid))
}

/// True se o path é um subvolume btrfs (não só diretório): a raiz de todo
/// subvolume tem o inode 256, a mesma conferência do `btrfs`. Direto no kernel,
/// sem um processo por consulta que pudesse falhar e passar por "não é".
pub fn is_subvolume(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    const SUBVOLUME_ROOT_INODE: u64 = 256;
    if !fs::metadata(path).is_ok_and(|m| m.is_dir() && m.ino() == SUBVOLUME_ROOT_INODE) {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: caminho C válido; statfs preenche a struct quando devolve 0.
    if unsafe { libc::statfs(c_path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: inicializado acima.
    unsafe { st.assume_init() }.f_type == libc::BTRFS_SUPER_MAGIC
}

/// Timestamp local formatado pra naming de backup.
/// Ex: "2026-04-26_19:57:24". Usa `date` pra evitar dep de chrono.
pub fn now_local_label() -> Result<String> {
    let out = crate::proc::command("date")
        .arg("+%Y-%m-%d_%H:%M:%S")
        .output()
        .context("date falhou")?;
    if !out.status.success() {
        bail!("date: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Extrai o campo `Creation time` da saída de `btrfs subvolume show`.
/// Retorna a string bruta (ex: "2026-04-30 17:32:41 -0400").
pub fn subvol_creation_time(path: &Path) -> Result<String> {
    let out = crate::proc::command("btrfs")
        .args(["subvolume", "show"])
        .arg(path)
        .output()
        .context("btrfs subvolume show falhou")?;
    if !out.status.success() {
        bail!(
            "show {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let s = String::from_utf8_lossy(&out.stdout);
    for line in s.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Creation time:") {
            return Ok(rest.trim().to_string());
        }
    }
    bail!(
        "Creation time não encontrado em btrfs subvolume show {}",
        path.display()
    )
}

/// Dispositivo do btrfs montado em `mountpoint`, sem o sufixo `[/subvol]`.
pub fn fs_device(mountpoint: &str) -> Result<String> {
    let out = crate::proc::command("findmnt")
        .args(["-no", "SOURCE", mountpoint])
        .output()
        .context("findmnt falhou")?;
    if !out.status.success() {
        bail!("findmnt {mountpoint}: {}", String::from_utf8_lossy(&out.stderr));
    }
    let source = String::from_utf8_lossy(&out.stdout);
    let device = source.trim().split('[').next().unwrap_or_default();
    if device.is_empty() {
        bail!("findmnt {mountpoint}: sem dispositivo");
    }
    Ok(device.to_string())
}

pub fn fs_uuid(mountpoint: &str) -> Result<String> {
    let out = crate::proc::command("findmnt")
        .args(["-no", "UUID", mountpoint])
        .output()
        .context("findmnt falhou")?;
    if !out.status.success() {
        bail!(
            "findmnt UUID {mountpoint}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        bail!("UUID vazio pra {mountpoint}");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::parse_nested_subvolumes;
    use std::path::PathBuf;

    #[test]
    fn termination_handler_still_ends_the_process_with_the_signal() {
        // Num filho: disposição de sinais é do processo inteiro (ver proc.rs).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            super::unmount_on_termination();
            unsafe { libc::raise(libc::SIGTERM) };
            unsafe { libc::_exit(0) }; // só chega aqui se o sinal não matou
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM);
    }

    #[test]
    fn a_missing_path_is_not_an_error_and_other_filesystems_have_no_id() {
        use std::path::Path;
        assert_eq!(super::subvol_id_if_exists(Path::new("/proc/nao-existe")).unwrap(), None);
        // Existe, mas não é btrfs: o ioctl falha, e isso continua sendo erro.
        assert!(super::subvol_id_if_exists(Path::new("/proc")).is_err());
        assert_eq!(super::fs_id(Path::new("/proc")).unwrap(), None);
        assert!(super::fs_id(Path::new("/proc/nao-existe")).is_err());
    }

    #[test]
    fn parses_nested_paths_relative_to_subvol() {
        let listing = "ID 257 gen 9 top level 256 path @/.snapshots\n\
                       ID 258 gen 10 top level 256 path @/var/lib/my dir/sub one\n";
        assert_eq!(
            parse_nested_subvolumes(listing, "@").unwrap(),
            vec![PathBuf::from(".snapshots"), PathBuf::from("var/lib/my dir/sub one")]
        );
        assert!(parse_nested_subvolumes("", "@").unwrap().is_empty());
        // Path de outro subvolume: listagem inesperada vira erro, não é ignorada.
        assert!(parse_nested_subvolumes("ID 1 gen 1 top level 5 path @home/x\n", "@").is_err());
    }

    #[test]
    fn parses_ids_of_all_and_of_mounted_subvolumes() {
        let listing = "ID 5209 gen 9 top level 5 path @\nID 6001 gen 8 top level 257 path @/.snapshots/12/snapshot\n";
        assert_eq!(
            super::parse_all_subvolumes(listing).unwrap(),
            [(5209, "@".to_string()), (6001, "@/.snapshots/12/snapshot".to_string())]
        );
        assert!(super::parse_all_subvolumes("lixo").is_err());

        let mounts = "29 1 0:26 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p4 rw,ssd,subvolid=5209,subvol=/@\n\
                      30 1 0:27 /@x /mnt rw shared:2 - btrfs /dev/sdb1 rw,subvolid=300,subvol=/@x\n\
                      31 1 0:28 / /tmp rw shared:3 - tmpfs tmpfs rw\n";
        assert_eq!(super::parse_mounted_subvol_ids(mounts), Some(vec![5209]));
        // O mesmo disco com outro nome, e um snapshot dele montado.
        let renamed = "29 1 0:26 /@ / rw shared:1 - btrfs /dev/root rw,subvolid=5209,subvol=/@\n\
                       30 1 0:26 /@/.snapshots/1/snapshot /mnt rw - btrfs /dev/nvme0n1p4 rw,subvolid=6001,subvol=/x\n";
        assert_eq!(super::parse_mounted_subvol_ids(renamed), Some(vec![5209, 6001]));
        assert_eq!(super::parse_mounted_subvol_ids("29 1 0:26 / / rw - overlay overlay rw\n"), None);
    }
}
