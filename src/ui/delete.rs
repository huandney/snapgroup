//! Tela do `snapg delete`: checkpoints e backups órfãos numa lista só, com o
//! espaço que a seleção libera no topo, recalculado a cada marcação. A lixeira
//! (`snapg trash`) usa a mesma tela, só com checkpoints, e o `snapg space` a
//! abre com a lixeira junto, depois da confirmação direta dos recomendados.

use crate::group::{self, Group, GroupId};
use crate::orphan::OrphanBackup;
use crate::ui::checkpoints::{
    ORIGIN_HEADER, ReviewCard, ReviewDecision, fit_name_and_origin, kernel_label, origin_cell, origin_width,
    review_cards,
};
use crate::ui::term::{AltScreen, CONTENT_INDENT, DISPLAY_VERSION, PAGE_INDENT, short_datetime, title};
use anyhow::{Context, Result, bail};
use console::{Key, Term, style};
use std::collections::{BTreeSet, HashMap};

/// Índices em `groups` e em `orphans` escolhidos para apagar, em ordem.
#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct DeletePlan {
    pub(crate) groups: Vec<usize>,
    pub(crate) orphans: Vec<usize>,
}

/// Espaço que a seleção libera, separado por tipo na ordem em que é somado:
/// lixeira, backups, não fixos, os do Snapper e fixos. Cada parte é o que ela acrescenta
/// às anteriores (o que dois tipos dividem conta uma vez, no primeiro).
/// Backups saem na hora; checkpoints, no purge da lixeira (ou na hora com
/// `--purge`).
pub(crate) enum Estimate {
    Pending,
    Unavailable(String),
    /// Partes em bytes de dados, os que voltam ao livre do `df`. `metadata` é o
    /// da seleção inteira: sai das árvores, mas fica reservado no btrfs.
    Ready { trash: u64, orphans: u64, auto: u64, snapper: u64, fixed: u64, metadata: u64, scanned: u64 },
}

/// Rosa dos checkpoints fixos: longe do amarelo ("agora") e do azul-claro
/// ("no purge") que marcam a seleção.
pub(crate) const FIXED_COLOR: u8 = 211;
/// Verde-cinza do que já está na lixeira, no `space`.
pub(crate) const TRASH_COLOR: u8 = 108;
/// Lilás dos snapshots do Snapper que o snapgroup não fez, no `space`.
pub(crate) const SNAPPER_COLOR: u8 = 140;

/// Para onde a seleção vai, e com isso o título, o rodapé e o bloco de espaço.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    /// `snapg delete`: checkpoints vão para a lixeira de `trash_days` dias, ou
    /// saem de vez com `--purge`.
    Delete { purge: bool, trash_days: u64 },
    /// Lixeira → Apagar de vez: tudo sai agora.
    TrashPurge,
    /// Lixeira → Restaurar para o pool: nada sai, então sem bloco de espaço.
    TrashRestore,
    /// `snapg space` → Enter: tudo sai agora. Os primeiros `trashed` grupos do
    /// contexto são os da lixeira, e os últimos `snapper`, os do Snapper que o
    /// snapgroup não fez.
    Space { trashed: usize, snapper: usize },
}

impl Mode {
    /// Quantos dos primeiros grupos mostrar na seção da lixeira.
    fn trashed(self) -> usize {
        match self {
            Mode::Space { trashed, .. } => trashed,
            _ => 0,
        }
    }

    /// Os do Snapper, no fim dos `total` grupos.
    fn snapper(self, total: usize) -> std::ops::Range<usize> {
        match self {
            Mode::Space { snapper, .. } => total - snapper..total,
            _ => total..total,
        }
    }

    /// Os checkpoints do snapgroup fora da lixeira.
    fn live(self, total: usize) -> std::ops::Range<usize> {
        self.trashed()..self.snapper(total).start
    }

    /// Os checkpoints marcados saem do disco ao confirmar.
    fn leaves_now(self) -> bool {
        matches!(self, Mode::Delete { purge: true, .. } | Mode::TrashPurge | Mode::Space { .. })
    }

    fn title(self) -> &'static str {
        match self {
            Mode::Delete { .. } => "Apagar",
            Mode::TrashPurge | Mode::Space { .. } => "Apagar de vez",
            Mode::TrashRestore => "Restaurar para o pool",
        }
    }
}

/// Coluna "Purga" da lixeira: quanto falta para o purge automático.
pub(crate) struct PurgeDue {
    pub(crate) label: String,
    /// Já venceu: sai no próximo save ou delete.
    pub(crate) expired: bool,
}

/// O que a tela precisa saber de fora dela.
pub(crate) struct DeleteContext<'a> {
    pub(crate) groups: &'a [Group],
    pub(crate) kernel_labels: &'a HashMap<GroupId, String>,
    /// Coluna Origem (`pacman ↑14` / `manual`); vazio = coluna escondida.
    pub(crate) origins: &'a HashMap<GroupId, String>,
    pub(crate) orphans: &'a [OrphanBackup],
    pub(crate) mode: Mode,
    /// Um por grupo da lixeira, na ordem de `groups`; vazio no `delete`.
    pub(crate) purge_due: &'a [PurgeDue],
    /// O que a confirmação direta apaga e a tecla `r` marca. Só no `space`.
    pub(crate) recommended: Option<&'a DeletePlan>,
}

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Group(usize),
    Orphan(usize),
}

struct Selection {
    groups: BTreeSet<usize>,
    orphans: BTreeSet<usize>,
    cursor: usize,
    offset: usize,
}

impl Selection {
    fn has(&self, row: Row) -> bool {
        match row {
            Row::Group(i) => self.groups.contains(&i),
            Row::Orphan(i) => self.orphans.contains(&i),
        }
    }

    fn toggle(&mut self, row: Row) {
        let (set, i) = match row {
            Row::Group(i) => (&mut self.groups, i),
            Row::Orphan(i) => (&mut self.orphans, i),
        };
        if !set.remove(&i) {
            set.insert(i);
        }
    }

    fn mark(&mut self, plan: &DeletePlan) {
        self.groups = plan.groups.iter().copied().collect();
        self.orphans = plan.orphans.iter().copied().collect();
    }

    fn is(&self, plan: &DeletePlan) -> bool {
        self.groups.iter().eq(&plan.groups) && self.orphans.iter().eq(&plan.orphans)
    }

    fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.orphans.is_empty()
    }
}

/// Marca todos de `all`, ou desmarca todos se já estavam marcados.
fn toggle_all(set: &mut BTreeSet<usize>, all: impl Iterator<Item = usize>) {
    let all: Vec<usize> = all.collect();
    if all.iter().all(|i| set.contains(i)) {
        for i in &all {
            set.remove(i);
        }
        return;
    }
    set.extend(all);
}

/// `t`: marca tudo da lista, ou desmarca tudo se já estava tudo marcado.
fn toggle_everything(ctx: &DeleteContext<'_>, sel: &mut Selection) {
    let everything = sel.groups.len() == ctx.groups.len() && sel.orphans.len() == ctx.orphans.len();
    if everything {
        sel.groups.clear();
        sel.orphans.clear();
        return;
    }
    sel.groups.extend(0..ctx.groups.len());
    sel.orphans.extend(0..ctx.orphans.len());
}

/// Lista da lixeira (sem órfãos), dentro do alternate screen de quem chama.
/// Apagar passa pela revisão; restaurar volta direto. `None` = esc ou
/// cancelado: quem chama volta ao menu.
pub(crate) fn select_trash_groups(
    ctx: &DeleteContext<'_>,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<Option<Vec<usize>>> {
    let rows: Vec<Row> = (0..ctx.groups.len()).map(Row::Group).collect();
    let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
    loop {
        if !pick(ctx, &rows, &mut sel, estimate)? {
            return Ok(None);
        }
        if ctx.mode == Mode::TrashRestore {
            return Ok(Some(sel.groups.into_iter().collect()));
        }
        let summary = summary_text(ctx, &sel, &estimate(&sel.groups, &sel.orphans));
        match review_cards(&review(ctx, &sel), "Lixeira", "Apagar permanentemente?", &summary)? {
            ReviewDecision::Proceed => return Ok(Some(sel.groups.into_iter().collect())),
            ReviewDecision::Back => continue,
            ReviewDecision::Cancel => return Ok(None),
        }
    }
}

/// Lista → revisão → plano. Esc na revisão volta para a lista com a seleção
/// intacta. `estimate` é chamado a cada redesenho e deve responder rápido.
pub(crate) fn select_delete_plan(
    ctx: &DeleteContext<'_>,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<Option<DeletePlan>> {
    if !Term::stdout().is_term() || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        bail!("snapg delete precisa de um terminal (use -y para o checkpoint mais recente)");
    }
    let _alt = AltScreen::enter();
    pick_and_review(ctx, Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 }, estimate)
}

/// `snapg space`: com `confirm`, pergunta direto pelos recomendados, e "Ver a
/// lista" abre a lista com eles marcados. Sem, a lista abre vazia. Chamado só
/// depois de uma tecla no relatório, então há um terminal.
pub(crate) fn select_space_plan(
    ctx: &DeleteContext<'_>,
    confirm: bool,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<Option<DeletePlan>> {
    let _alt = AltScreen::enter();
    let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
    if let Some(plan) = ctx.recommended.filter(|_| confirm) {
        sel.mark(plan);
    }
    // Vazia também quando outro processo apagou os recomendados no meio.
    if sel.is_empty() {
        return pick_and_review(ctx, sel, estimate);
    }
    match confirm_recommended(ctx, &sel, estimate)? {
        Answer::Yes => Ok(ctx.recommended.cloned()),
        Answer::No => Ok(None),
        Answer::List => pick_and_review(ctx, sel, estimate),
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Answer {
    No,
    Yes,
    List,
}

const ANSWERS: [(Answer, &str); 3] = [(Answer::No, "Não"), (Answer::Yes, "Sim"), (Answer::List, "Ver a lista")];

/// "Apagar de vez os 99 recomendados?", com o cursor em "Não". Redesenha quando
/// a leitura do disco termina.
fn confirm_recommended(
    ctx: &DeleteContext<'_>,
    sel: &Selection,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<Answer> {
    let term = Term::stdout();
    let _input = InputMode::enter()?;
    let _ = term.hide_cursor();
    let mut at = 0;
    let mut drawn: Option<(usize, bool, (u16, u16))> = None;
    let answer = loop {
        let est = estimate(&sel.groups, &sel.orphans);
        let state = (at, matches!(est, Estimate::Pending), term.size());
        if drawn != Some(state) {
            let body: Vec<String> =
                confirm_lines(ctx, sel, &est, at).into_iter().map(|line| format!("{line}\x1b[K")).collect();
            term.write_str(&format!("\x1b[H{}\x1b[J", body.join("\n"))).context("desenhar a tela")?;
            drawn = Some(state);
        }
        if !key_ready(150)? {
            continue;
        }
        match term.read_key_raw().context("ler tecla")? {
            Key::ArrowLeft | Key::ArrowUp => at = at.saturating_sub(1),
            Key::ArrowRight | Key::ArrowDown => at = (at + 1).min(ANSWERS.len() - 1),
            Key::Tab => at = (at + 1) % ANSWERS.len(),
            Key::Enter => break ANSWERS[at].0,
            Key::Escape | Key::CtrlC | Key::Char('q') => break Answer::No,
            _ => {}
        }
    };
    let _ = term.show_cursor();
    Ok(answer)
}

fn confirm_lines(ctx: &DeleteContext<'_>, sel: &Selection, est: &Estimate, at: usize) -> Vec<String> {
    let marked = sel.groups.len() + sel.orphans.len();
    let what = if marked == 1 { "o item recomendado".to_string() } else { format!("os {marked} recomendados") };
    let (freed, sizes) = match est {
        Estimate::Pending => ("calculando o espaço…".to_string(), None),
        Estimate::Unavailable(_) => ("espaço indisponível".to_string(), None),
        Estimate::Ready { trash, orphans, auto, fixed, snapper, .. } => (
            format!("libera {}", human_bytes(trash + orphans + auto + fixed + snapper)),
            Some([*trash, *orphans, *auto, *snapper]),
        ),
    };
    let trashed = ctx.mode.trashed();
    let in_trash = sel.groups.iter().filter(|&&i| i < trashed).count();
    let foreign = ctx.mode.snapper(ctx.groups.len());
    let snapper = sel.groups.iter().filter(|i| foreign.contains(i)).count();
    let fixed = sel.groups.iter().filter(|&&i| i < trashed && !group::is_auto(&ctx.groups[i])).count();
    let fixed = match fixed {
        0 => String::new(),
        1 => ", 1 fixo".to_string(),
        n => format!(", {n} fixos"),
    };
    let kinds = [
        (Paint::Trash, "lixeira", in_trash, fixed),
        (Paint::Now, "backups órfãos", sel.orphans.len(), String::new()),
        (Paint::Purge, "não fixos", sel.groups.len() - in_trash - snapper, String::new()),
        (Paint::Snapper, "outros do Snapper", snapper, String::new()),
    ];
    let mut out = vec![
        format!("{PAGE_INDENT}{} {}", style("SnapGroup").color256(214).bold(), style(DISPLAY_VERSION).dim()),
        format!("{PAGE_INDENT}{} {}", title("▪"), title(ctx.mode.title())),
        String::new(),
        format!("{CONTENT_INDENT}{}  {freed}", style(format!("Apagar de vez {what}?")).bold()),
        format!("{CONTENT_INDENT}{}", style("sem lixeira, não dá para desfazer").red()),
        String::new(),
    ];
    for (i, (kind, name, count, note)) in kinds.into_iter().enumerate().filter(|(_, (_, _, count, _))| *count > 0) {
        let size = sizes.map_or(String::new(), |sizes| human_bytes(sizes[i]));
        out.push(format!(
            "{CONTENT_INDENT}{} {name:<20}{size:>10}   {}",
            paint("■".to_string(), kind),
            style(format!("{}{note}", items_text(count))).dim()
        ));
    }
    out.push(String::new());
    let answers: Vec<String> = ANSWERS
        .iter()
        .enumerate()
        .map(|(i, (_, text))| if i == at { style(format!("> {text}")).bold().to_string() } else { format!("  {text}") })
        .collect();
    out.push(format!("{CONTENT_INDENT}{}", answers.join("    ")));
    out.push(String::new());
    out.push(format!("{CONTENT_INDENT}{}", style("←/→ escolhe · enter confirma · esc sai").dim()));
    out
}

fn pick_and_review(
    ctx: &DeleteContext<'_>,
    mut sel: Selection,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<Option<DeletePlan>> {
    let rows = plan_rows(ctx);
    let prompt = |sel: &Selection| match ctx.mode {
        Mode::Space { .. } => format!("Apagar {}?", items_text(sel.groups.len() + sel.orphans.len())),
        _ => "Apagar?".to_string(),
    };
    loop {
        if !pick(ctx, &rows, &mut sel, estimate)? {
            return Ok(None);
        }
        let summary = summary_text(ctx, &sel, &estimate(&sel.groups, &sel.orphans));
        match review_cards(&review(ctx, &sel), ctx.mode.title(), &prompt(&sel), &summary)? {
            ReviewDecision::Proceed => {
                return Ok(Some(DeletePlan {
                    groups: sel.groups.into_iter().collect(),
                    orphans: sel.orphans.into_iter().collect(),
                }));
            }
            ReviewDecision::Back => continue,
            ReviewDecision::Cancel => return Ok(None),
        }
    }
}

/// Itens na ordem da tela: a lixeira (só no `space`) vem antes dos órfãos, que
/// ali são oferecidos antes dos checkpoints.
fn plan_rows(ctx: &DeleteContext<'_>) -> Vec<Row> {
    let groups = |range: std::ops::Range<usize>| range.map(Row::Group);
    let orphans = (0..ctx.orphans.len()).map(Row::Orphan);
    let trashed = ctx.mode.trashed();
    match ctx.mode {
        Mode::Space { .. } => groups(0..trashed).chain(orphans).chain(groups(trashed..ctx.groups.len())).collect(),
        _ => groups(0..ctx.groups.len()).chain(orphans).collect(),
    }
}

fn items_text(n: usize) -> String {
    if n == 1 { "1 item".to_string() } else { format!("{n} itens") }
}

/// Laço de teclas da lista. `true` = enter com algo marcado; `false` = saiu.
fn pick(
    ctx: &DeleteContext<'_>,
    rows: &[Row],
    sel: &mut Selection,
    estimate: &mut dyn FnMut(&BTreeSet<usize>, &BTreeSet<usize>) -> Estimate,
) -> Result<bool> {
    let term = Term::stdout();
    let _input = InputMode::enter()?;
    let _ = term.hide_cursor();
    let mut drawn: Option<(bool, (u16, u16))> = None;
    let mut dirty = true;
    loop {
        // Restaurar não libera nada: sem estimativa, a leitura nem começa. O
        // primeiro quadro também sai sem ela: na lixeira, a primeira chamada
        // inicia a leitura e lê os ids dos subvolumes, o que leva segundos, e
        // a tela ficaria em branco nesse tempo.
        let est = if ctx.mode == Mode::TrashRestore || drawn.is_none() {
            Estimate::Pending
        } else {
            estimate(&sel.groups, &sel.orphans)
        };
        let pending = matches!(est, Estimate::Pending);
        let size = term.size();
        if dirty || drawn != Some((pending, size)) {
            let frame = render(ctx, rows, sel, &est, size);
            term.write_str(&frame).context("desenhar a tela")?;
            drawn = Some((pending, size));
            dirty = false;
        }
        if !key_ready(150)? {
            continue;
        }
        let page = list_height(ctx.mode, size.0).max(1);
        let last = rows.len().saturating_sub(1);
        match term.read_key_raw().context("ler tecla")? {
            Key::ArrowUp => sel.cursor = sel.cursor.saturating_sub(1),
            Key::ArrowDown => sel.cursor = (sel.cursor + 1).min(last),
            Key::PageUp => sel.cursor = sel.cursor.saturating_sub(page),
            Key::PageDown => sel.cursor = (sel.cursor + page).min(last),
            Key::Home => sel.cursor = 0,
            Key::End => sel.cursor = last,
            Key::Char(' ') => {
                if let Some(&row) = rows.get(sel.cursor) {
                    sel.toggle(row);
                }
            }
            Key::Char('o') => toggle_all(&mut sel.orphans, 0..ctx.orphans.len()),
            Key::Char('n') => toggle_all(
                &mut sel.groups,
                ctx.mode.live(ctx.groups.len()).filter(|&i| group::is_auto(&ctx.groups[i])),
            ),
            Key::Char('f') => toggle_all(
                &mut sel.groups,
                ctx.mode.live(ctx.groups.len()).filter(|&i| !group::is_auto(&ctx.groups[i])),
            ),
            Key::Char('v') if ctx.mode.trashed() == 0 => toggle_all(
                &mut sel.groups,
                (0..ctx.purge_due.len()).filter(|&i| ctx.purge_due[i].expired),
            ),
            Key::Char('s') => toggle_all(&mut sel.groups, ctx.mode.snapper(ctx.groups.len())),
            Key::Char('l') => toggle_all(&mut sel.groups, 0..ctx.mode.trashed()),
            Key::Char('r') => {
                if let Some(plan) = ctx.recommended {
                    sel.mark(plan);
                }
            }
            Key::Char('t') => toggle_everything(ctx, sel),
            Key::Enter if !sel.is_empty() => {
                let _ = term.show_cursor();
                return Ok(true);
            }
            Key::Escape | Key::CtrlC | Key::Char('q') => {
                let _ = term.show_cursor();
                return Ok(false);
            }
            _ => continue,
        }
        dirty = true;
    }
}

/// Linhas fixas fora da lista: cabeçalho (2), espaço em branco, bloco Espaço
/// (4, ou só a contagem ao restaurar), branco, e no rodapé branco + dica.
fn fixed_lines(mode: Mode) -> usize {
    if mode == Mode::TrashRestore {
        return 7;
    }
    if matches!(mode, Mode::Space { .. }) {
        return 11; // dicas em duas linhas
    }
    10
}

/// Linhas da lista: o que sobra da altura. Mínimo 1, para o quadro nunca
/// passar da tela a partir de `fixed_lines + 1` linhas.
fn list_height(mode: Mode, rows: u16) -> usize {
    (rows as usize).saturating_sub(fixed_lines(mode)).max(1)
}

fn render(
    ctx: &DeleteContext<'_>,
    rows: &[Row],
    sel: &mut Selection,
    est: &Estimate,
    (height, width): (u16, u16),
) -> String {
    let width = width as usize;
    let mut out: Vec<String> = Vec::new();
    out.push(format!(
        "{PAGE_INDENT}{} {}",
        style("SnapGroup").color256(214).bold(),
        style(DISPLAY_VERSION).dim()
    ));
    let warning = match ctx.mode {
        Mode::Space { .. } => format!("  {}", style("sem lixeira, não dá para desfazer").red()),
        _ => String::new(),
    };
    out.push(format!("{PAGE_INDENT}{} {}{warning}", title("▪"), title(ctx.mode.title())));
    out.push(String::new());
    out.extend(space_block(ctx, sel, est, width));
    out.push(String::new());

    let (list, cursor_line) = list_lines(ctx, rows, sel, width);
    let height = list_height(ctx.mode, height);
    if cursor_line < sel.offset + 2 {
        sel.offset = cursor_line.saturating_sub(2);
    }
    if cursor_line >= sel.offset + height {
        sel.offset = cursor_line + 1 - height;
    }
    sel.offset = sel.offset.min(list.len().saturating_sub(height));
    let visible = &list[sel.offset..(sel.offset + height).min(list.len())];
    out.extend(visible.iter().cloned());
    for _ in visible.len()..height {
        out.push(String::new());
    }

    out.push(String::new());
    // No `space` são mais tipos: "espaço marca" desce para a segunda linha.
    let space = matches!(ctx.mode, Mode::Space { .. });
    let mut keys = if space { Vec::new() } else { vec!["espaço marca"] };
    if ctx.recommended.is_some() {
        keys.push("r recomendados");
    }
    if ctx.mode.trashed() > 0 {
        keys.push("l lixeira");
    }
    let live = &ctx.groups[ctx.mode.live(ctx.groups.len())];
    if !ctx.orphans.is_empty() {
        keys.push("o órfãos");
    }
    if live.iter().any(group::is_auto) {
        keys.push("n não fixos");
    }
    if live.iter().any(|g| !group::is_auto(g)) {
        keys.push("f fixos");
    }
    // No `space`, `l` já marca a lixeira, e as dicas não caberiam em 80 colunas.
    if ctx.mode.trashed() == 0 && ctx.purge_due.iter().any(|due| due.expired) {
        keys.push("v vencidos");
    }
    if !ctx.mode.snapper(ctx.groups.len()).is_empty() {
        keys.push("s Snapper");
    }
    if space {
        out.push(format!("{CONTENT_INDENT}{}", style(keys.join(" · ")).dim()));
        keys = vec!["espaço marca"];
    }
    keys.push("t tudo");
    keys.push(match ctx.mode {
        Mode::TrashRestore => "enter restaura",
        _ => "enter revisa",
    });
    keys.push(match ctx.mode {
        Mode::Delete { .. } | Mode::Space { .. } => "esc sai",
        _ => "esc volta",
    });
    let position = if list.len() > height {
        format!("   {}/{}", sel.cursor + 1, rows.len())
    } else {
        String::new()
    };
    out.push(format!("{CONTENT_INDENT}{}{}", style(keys.join(" · ")).dim(), style(position).dim()));

    // Reescreve no lugar (sem limpar a tela inteira): evita o piscar. A última
    // linha não ganha `\n`: com o quadro na altura exata do terminal, ele
    // rolaria a tela e o cabeçalho sairia pelo topo.
    let body: Vec<String> = out.into_iter().map(|line| format!("{line}\x1b[K")).collect();
    format!("\x1b[H{}\x1b[J", body.join("\n"))
}

fn space_block(ctx: &DeleteContext<'_>, sel: &Selection, est: &Estimate, width: usize) -> Vec<String> {
    if ctx.mode == Mode::TrashRestore {
        return vec![format!("{CONTENT_INDENT}{}", style(counts_text(ctx, sel)).dim())];
    }
    let cells = width.saturating_sub(CONTENT_INDENT.len() + 2).clamp(10, 60);
    let heading = match est {
        Estimate::Pending => format!("{PAGE_INDENT}{} {}", title("▪ Espaço"), style("calculando…").dim()),
        _ => format!("{PAGE_INDENT}{}", title("▪ Espaço")),
    };
    let (bar, text) = match est {
        Estimate::Pending => (
            style("░".repeat(cells)).dim().to_string(),
            style("lendo o disco para calcular o espaço que a seleção libera").dim().to_string(),
        ),
        Estimate::Unavailable(reason) => (
            style("░".repeat(cells)).dim().to_string(),
            style(format!("espaço indisponível: {reason}")).dim().to_string(),
        ),
        Estimate::Ready { trash, orphans, auto, fixed, snapper, scanned, .. } if matches!(ctx.mode, Mode::Space { .. }) => (
            space_bar(
                &[
                    (*trash, Paint::Trash),
                    (*orphans, Paint::Now),
                    (*auto, Paint::Purge),
                    (*snapper, Paint::Snapper),
                    (*fixed, Paint::Fixed),
                ],
                *scanned,
                cells,
            ),
            space_freed_text(sel, [*trash, *orphans, *auto, *snapper, *fixed], width.saturating_sub(CONTENT_INDENT.len())),
        ),
        Estimate::Ready { orphans, auto, fixed, metadata, scanned, .. } => (
            space_bar(&[(*orphans, Paint::Now), (*auto, Paint::Purge), (*fixed, Paint::Fixed)], *scanned, cells),
            freed_text(ctx, sel, *orphans, *auto, *fixed) + &metadata_note(sel, *metadata),
        ),
    };
    vec![
        heading,
        format!("{CONTENT_INDENT}{bar}"),
        format!("{CONTENT_INDENT}{text}"),
        format!("{CONTENT_INDENT}{}", style(counts_text(ctx, sel)).dim()),
    ]
}

/// " · +248 MiB de metadados ficam reservados", apagado: não entra no `df`.
fn metadata_note(sel: &Selection, metadata: u64) -> String {
    if sel.is_empty() || metadata == 0 {
        return String::new();
    }
    style(format!(" · +{} de metadados ficam reservados", human_bytes(metadata))).dim().to_string()
}

#[derive(Clone, Copy)]
enum Paint {
    Trash,
    Now,
    Purge,
    Fixed,
    Snapper,
}

fn paint(text: String, paint: Paint) -> String {
    match paint {
        Paint::Trash => style(text).color256(TRASH_COLOR).to_string(),
        Paint::Now => style(text).yellow().to_string(),
        Paint::Purge => style(text).cyan().to_string(),
        Paint::Fixed => style(text).color256(FIXED_COLOR).to_string(),
        Paint::Snapper => style(text).color256(SNAPPER_COLOR).to_string(),
    }
}

/// "libera 8.6 GiB agora · 2.1 GiB não fixos + 1.1 GiB fixos no purge da
/// lixeira", na cor de cada parte da barra. Com `--purge`, tudo sai agora.
fn freed_text(ctx: &DeleteContext<'_>, sel: &Selection, orphans: u64, auto: u64, fixed: u64) -> String {
    if sel.is_empty() {
        return style("marque itens para ver quanto espaço sai").dim().to_string();
    }
    let dot = style(" · ").dim().to_string();
    let plus = style(" + ").dim().to_string();
    let mut checkpoints = Vec::new();
    if auto > 0 {
        checkpoints.push(paint(format!("{} não fixos", human_bytes(auto)), Paint::Purge));
    }
    if fixed > 0 {
        checkpoints.push(paint(format!("{} fixos", human_bytes(fixed)), Paint::Fixed));
    }
    let checkpoints = checkpoints.join(&plus);
    let backups = paint(format!("{} backups", human_bytes(orphans)), Paint::Now);
    if ctx.mode.leaves_now() {
        let mut all = Vec::new();
        if orphans > 0 {
            all.push(backups);
        }
        if !checkpoints.is_empty() {
            all.push(checkpoints);
        }
        if all.is_empty() {
            return style("libera 0 MiB").dim().to_string();
        }
        return format!("{} {}{}", style("libera").dim(), all.join(&plus), style(" agora").dim());
    }
    let mut parts = Vec::new();
    if !sel.orphans.is_empty() {
        parts.push(format!("{} {}", style("libera").dim(), paint(format!("{} agora", human_bytes(orphans)), Paint::Now)));
    }
    if !checkpoints.is_empty() {
        parts.push(format!("{checkpoints}{}", style(" no purge da lixeira").dim()));
    }
    if parts.is_empty() {
        return style("a seleção não libera espaço sozinha").dim().to_string();
    }
    parts.join(&dot)
}

/// "libera 142.5 GiB: 38.6 lixeira, 19.8 órfãos, 84.1 não fixos". Sem repetir
/// "GiB" para caber; com os cinco tipos em 80 colunas, saem as casas decimais.
fn space_freed_text(sel: &Selection, bytes: [u64; 5], width: usize) -> String {
    if sel.is_empty() {
        return style("marque itens para ver quanto espaço sai").dim().to_string();
    }
    const NAMES: [(&str, Paint); 5] = [
        ("lixeira", Paint::Trash),
        ("órfãos", Paint::Now),
        ("não fixos", Paint::Purge),
        ("Snapper", Paint::Snapper),
        ("fixos", Paint::Fixed),
    ];
    let total = format!("{} {}", style("libera").dim(), human_bytes(bytes.iter().sum()));
    let text = |decimals: bool| {
        let parts: Vec<String> = bytes
            .into_iter()
            .zip(NAMES)
            .filter(|(bytes, _)| *bytes > 0)
            .map(|(bytes, (name, kind))| {
                let (number, unit) = human_bytes_parts(bytes);
                let number = match unit {
                    "GiB" if decimals => number,
                    "GiB" => format!("{:.0}", bytes as f64 / (1u64 << 30) as f64),
                    _ => format!("{number} {unit}"),
                };
                paint(format!("{number} {name}"), kind)
            })
            .collect();
        if parts.is_empty() {
            return total.clone();
        }
        format!("{total}{}{}", style(": ").dim(), parts.join(&style(", ").dim().to_string()))
    };
    let exact = text(true);
    let fits = |text: &String| console::measure_text_width(text) <= width;
    // Nem sem as casas: só o total, e a barra mostra as partes.
    [exact, text(false)].into_iter().find(fits).unwrap_or(total)
}

/// Barra na escala de tudo que o disco guarda (dados + metadados lidos), uma
/// cor por tipo, na ordem dada.
fn space_bar(parts: &[(u64, Paint)], scanned: u64, cells: usize) -> String {
    let mut bar = String::new();
    let mut used = 0;
    for &(bytes, kind) in parts {
        if bytes == 0 || scanned == 0 {
            continue;
        }
        let eighths = ((bytes as f64 / scanned as f64 * (cells * 8) as f64).round() as usize).max(1);
        used += eighths.div_ceil(8);
        bar.push_str(&paint(blocks(eighths), kind));
    }
    bar.push_str(&style("░".repeat(cells.saturating_sub(used))).dim().to_string());
    bar
}

fn blocks(eighths: usize) -> String {
    const PARTIAL: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    format!("{}{}", "█".repeat(eighths / 8), PARTIAL[eighths % 8])
}

fn counts_text(ctx: &DeleteContext<'_>, sel: &Selection) -> String {
    if matches!(ctx.mode, Mode::Space { .. }) {
        let marked = sel.groups.len() + sel.orphans.len();
        let all = ctx.groups.len() + ctx.orphans.len();
        let by = if marked > 0 && ctx.recommended.is_some_and(|plan| sel.is(plan)) { " pela recomendação" } else { "" };
        return format!("{marked} de {} marcados{by}", items_text(all));
    }
    let mut parts = Vec::new();
    if !ctx.groups.is_empty() {
        let dest = match ctx.mode {
            Mode::Delete { purge: false, trash_days } => format!("lixeira ({trash_days} dias)"),
            Mode::TrashRestore => "voltam ao pool".to_string(),
            _ => "apagados de vez".to_string(),
        };
        parts.push(format!("{} de {} checkpoints → {dest}", sel.groups.len(), ctx.groups.len()));
    }
    if !ctx.orphans.is_empty() {
        let subvols: usize = sel.orphans.iter().map(|&i| ctx.orphans[i].subvols.len()).sum();
        let extra = if subvols > 0 { format!(" ({subvols} subvolumes)") } else { String::new() };
        parts.push(format!("{} de {} backups → agora{extra}", sel.orphans.len(), ctx.orphans.len()));
    }
    parts.join(" · ")
}

const NAME_MAX: usize = 36;
const PURGE_HEADER: &str = "Purga";
const DATE_WIDTH: usize = 16;
const FIX_WIDTH: usize = 4;

/// Linhas da lista (seções, cabeçalhos de coluna e itens) e a linha do cursor.
/// A ordem das seções é a de `plan_rows`.
fn list_lines(ctx: &DeleteContext<'_>, rows: &[Row], sel: &Selection, width: usize) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let mut cursor_line = 0;
    let trashed = ctx.mode.trashed();
    let checkpoints = ctx.mode.live(ctx.groups.len());
    let snapper = ctx.mode.snapper(ctx.groups.len());
    let space = matches!(ctx.mode, Mode::Space { .. });
    if trashed > 0 {
        group_section(ctx, rows, sel, width, "▪ Lixeira", 0..trashed, &mut lines, &mut cursor_line);
    }
    if !space && !checkpoints.is_empty() {
        group_section(ctx, rows, sel, width, "▪ Checkpoints", checkpoints.clone(), &mut lines, &mut cursor_line);
    }
    if !ctx.orphans.is_empty() {
        separate(&mut lines);
        orphan_section(ctx, rows, sel, &mut lines, &mut cursor_line);
    }
    if space && !checkpoints.is_empty() {
        separate(&mut lines);
        group_section(ctx, rows, sel, width, "▪ Checkpoints", checkpoints, &mut lines, &mut cursor_line);
    }
    if !snapper.is_empty() {
        separate(&mut lines);
        group_section(ctx, rows, sel, width, "▪ Outros do Snapper", snapper, &mut lines, &mut cursor_line);
    }
    (lines, cursor_line)
}

fn separate(lines: &mut Vec<String>) {
    if !lines.is_empty() {
        lines.push(String::new());
    }
}

/// "> ■ " antes de cada item.
const ITEM_PREFIX: usize = CONTENT_INDENT.len() + 4;

/// As larguras saem de todos os grupos, para as seções ficarem alinhadas.
#[allow(clippy::too_many_arguments)]
fn group_section(
    ctx: &DeleteContext<'_>,
    rows: &[Row],
    sel: &Selection,
    width: usize,
    heading: &str,
    range: std::ops::Range<usize>,
    lines: &mut Vec<String>,
    cursor_line: &mut usize,
) {
    let kernel_w = ctx
        .groups
        .iter()
        .map(|g| kernel_label(ctx.kernel_labels, g.id).chars().count())
        .max()
        .unwrap_or(0)
        .max("Kernel".len());
    let purge_w = ctx
        .purge_due
        .iter()
        .map(|due| due.label.chars().count())
        .max()
        .map(|w| w.max(PURGE_HEADER.len()));
    let fixed = ITEM_PREFIX + FIX_WIDTH + 2 + 3 + kernel_w + 3 + DATE_WIDTH + purge_w.map_or(0, |w| w + 3);
    let wanted_name = ctx
        .groups
        .iter()
        .map(|g| group::description(g).chars().count())
        .max()
        .unwrap_or(0)
        .clamp("Nome".len(), NAME_MAX);
    let (name_w, origin_w) =
        fit_name_and_origin(wanted_name, origin_width(ctx.origins), width.saturating_sub(fixed));
    let origin_header = if origin_w > 0 { format!("{ORIGIN_HEADER:<origin_w$}   ") } else { String::new() };
    lines.push(format!("{PAGE_INDENT}{}", title(heading)));
    let purge_header = purge_w
        .filter(|_| range.start < ctx.purge_due.len())
        .map(|w| format!("   {PURGE_HEADER:<w$}"))
        .unwrap_or_default();
    lines.push(style(format!(
        "{}{:FIX_WIDTH$}  {:<name_w$}   {origin_header}{:<kernel_w$}   {:<DATE_WIDTH$}{purge_header}",
        " ".repeat(ITEM_PREFIX),
        "",
        "Nome",
        "Kernel",
        "Data"
    ))
    .dim()
    .to_string());
    for i in range {
        let g = &ctx.groups[i];
        let row = Row::Group(i);
        let at_cursor = rows.get(sel.cursor) == Some(&row);
        if at_cursor {
            *cursor_line = lines.len();
        }
        let trashed = i < ctx.mode.trashed();
        let foreign = ctx.mode.snapper(ctx.groups.len()).contains(&i);
        let fix = if foreign || group::is_auto(g) { "" } else { "fixo" };
        let name = fit(group::description(g), name_w);
        let purge = match (ctx.purge_due.get(i), purge_w) {
            (Some(due), Some(w)) if due.expired => format!("   {}", style(format!("{:<w$}", due.label)).yellow()),
            (Some(due), Some(w)) => format!("   {:<w$}", due.label),
            _ => String::new(),
        };
        let rest = format!(
            "   {}{:<kernel_w$}   {:<DATE_WIDTH$}{purge}",
            origin_cell(ctx.origins, g.id, origin_w),
            kernel_label(ctx.kernel_labels, g.id),
            short_datetime(group::date(g))
        );
        let kind = match fix {
            _ if trashed => Paint::Trash,
            _ if foreign => Paint::Snapper,
            "" => Paint::Purge,
            _ => Paint::Fixed,
        };
        let fix = format!("{fix:<FIX_WIDTH$}  ");
        lines.push(item_line(at_cursor, sel.has(row), kind, &fix, &name, &rest));
    }
}

fn orphan_section(
    ctx: &DeleteContext<'_>,
    rows: &[Row],
    sel: &Selection,
    lines: &mut Vec<String>,
    cursor_line: &mut usize,
) {
    let members_w = ctx
        .orphans
        .iter()
        .map(|o| members_text(o).chars().count())
        .max()
        .unwrap_or(0)
        .max("Subvolumes".len());
    lines.push(format!(
        "{PAGE_INDENT}{} {}",
        title("▪ Backups órfãos"),
        style("restos de restores fora do Snapper, sem lixeira").dim()
    ));
    lines.push(style(format!(
        "{}{:FIX_WIDTH$}  {:<DATE_WIDTH$}   {:<members_w$}   Origem",
        " ".repeat(ITEM_PREFIX),
        "",
        "Criado",
        "Subvolumes"
    ))
    .dim()
    .to_string());
    for (i, o) in ctx.orphans.iter().enumerate() {
        let row = Row::Orphan(i);
        let at_cursor = rows.get(sel.cursor) == Some(&row);
        if at_cursor {
            *cursor_line = lines.len();
        }
        let name = format!("{:<DATE_WIDTH$}", short_datetime(&o.created));
        let rest = format!("   {:<members_w$}   {}", members_text(o), style(origin(o)).dim());
        lines.push(item_line(at_cursor, sel.has(row), Paint::Now, &" ".repeat(FIX_WIDTH + 2), &name, &rest));
    }
}

/// Marcado: `■` e o nome na cor do tipo (a mesma da barra), o resto da linha
/// em negrito. O rótulo "fixo" diz o tipo, sempre apagado.
fn item_line(at_cursor: bool, marked: bool, kind: Paint, fix: &str, name: &str, rest: &str) -> String {
    let cursor = if at_cursor { ">" } else { " " };
    let fix = style(fix).dim();
    if !marked {
        return format!("{CONTENT_INDENT}{cursor} {} {fix}{name}{rest}", style("□").dim());
    }
    let mark = paint("■".to_string(), kind);
    let name = style(paint(name.to_string(), kind)).bold();
    format!("{CONTENT_INDENT}{cursor} {mark} {fix}{name}{}", style(rest).bold())
}

/// `@ @home @root`, com a contagem quando uma base aparece mais de uma vez.
fn members_text(o: &OrphanBackup) -> String {
    let bases = o.bases.join(" ");
    if o.subvols.len() > o.bases.len() {
        return format!("{bases} ({})", o.subvols.len());
    }
    bases
}

/// O `limine-snapper-restore` grava o rótulo em ISO UTC (`…T03:03:12.448Z`);
/// `YYYY-MM-DD_HH:MM:SS` é o formato do snapg antigo e do btrfs-assistant.
fn origin(o: &OrphanBackup) -> &'static str {
    if o.label.contains('T') && o.label.ends_with('Z') {
        return "restore do Limine";
    }
    "snapg antigo ou btrfs-assistant"
}

fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return format!("{text:<width$}");
    }
    let cut: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{cut}…")
}

fn review(ctx: &DeleteContext<'_>, sel: &Selection) -> Vec<ReviewCard> {
    let dest = if ctx.mode.leaves_now() { "apagado de vez" } else { "lixeira" };
    let mut cards = Vec::new();
    for &i in &sel.groups {
        let g = &ctx.groups[i];
        let dest = if i < ctx.mode.trashed() { "da lixeira, apagado de vez" } else { dest };
        let name = group::description(g).trim();
        if ctx.mode.snapper(ctx.groups.len()).contains(&i) {
            let numbers: Vec<String> = g.members.iter().map(|m| format!("#{}", m.snapshot.number)).collect();
            cards.push(ReviewCard {
                title: name.to_string(),
                detail: format!("{}  ·  Snapper {}  ·  → {dest}", short_datetime(group::date(g)), numbers.join(" e ")),
            });
            continue;
        }
        cards.push(ReviewCard {
            title: if name.is_empty() { format!("#{}", g.id) } else { name.to_string() },
            detail: format!(
                "{}  ·  kernel {}  ·  {} membros  ·  → {dest}",
                short_datetime(group::date(g)),
                kernel_label(ctx.kernel_labels, g.id),
                g.members.len()
            ),
        });
    }
    for &i in &sel.orphans {
        let o = &ctx.orphans[i];
        cards.push(ReviewCard {
            title: format!("backup {}  ·  {}", short_datetime(&o.created), members_text(o)),
            detail: format!("{}  ·  → apagado agora", o.subvols.join("  ")),
        });
    }
    cards
}

fn summary_text(ctx: &DeleteContext<'_>, sel: &Selection, est: &Estimate) -> String {
    let mut parts = Vec::new();
    if matches!(ctx.mode, Mode::Space { .. }) {
        if let Estimate::Ready { trash, orphans, auto, fixed, snapper, .. } = est {
            parts.push(format!("libera {} agora", human_bytes(trash + orphans + auto + fixed + snapper)));
        }
        parts.push("não dá para desfazer".to_string());
        return parts.join(" · ");
    }
    if !sel.groups.is_empty() {
        let dest = if ctx.mode.leaves_now() { "apagados de vez" } else { "para a lixeira" };
        parts.push(format!("{} checkpoints {dest}", sel.groups.len()));
    }
    if !sel.orphans.is_empty() {
        parts.push(format!("{} backups apagados agora, sem lixeira", sel.orphans.len()));
    }
    if let Estimate::Ready { orphans, auto, fixed, .. } = est {
        let now = if ctx.mode.leaves_now() { orphans + auto + fixed } else { *orphans };
        if now > 0 {
            parts.push(format!("libera {} agora", human_bytes(now)));
        }
    }
    if ctx.mode == Mode::TrashPurge {
        parts.push("não dá para desfazer".to_string());
    }
    parts.join(" · ")
}

pub(crate) fn human_bytes(bytes: u64) -> String {
    let (number, unit) = human_bytes_parts(bytes);
    format!("{number} {unit}")
}

/// Número e unidade separados, para quem precisa compor (ex.: "107.4 → 111.2 GiB").
pub(crate) fn human_bytes_parts(bytes: u64) -> (String, &'static str) {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    if bytes as f64 >= GIB {
        return (format!("{:.1}", bytes as f64 / GIB), "GiB");
    }
    (format!("{:.0}", bytes as f64 / MIB), "MiB")
}

/// Terminal sem modo canônico, eco e sinais enquanto a lista está aberta: as
/// teclas chegam uma a uma e o `poll` vê cada uma, e o laço pode redesenhar
/// quando a leitura do disco termina sem esperar tecla. Ctrl+C chega como
/// tecla e cancela. A saída continua processada (`\n` vira nova linha).
struct InputMode {
    original: libc::termios,
}

impl InputMode {
    fn enter() -> Result<Self> {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr preenche o termios quando devolve 0.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } != 0 {
            bail!("tcgetattr: {}", std::io::Error::last_os_error());
        }
        // SAFETY: inicializado pelo tcgetattr acima.
        let original = unsafe { termios.assume_init() };
        let mut mode = original;
        mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        mode.c_cc[libc::VMIN] = 1;
        mode.c_cc[libc::VTIME] = 0;
        // SAFETY: termios válido, fd do terminal.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode) } != 0 {
            bail!("tcsetattr: {}", std::io::Error::last_os_error());
        }
        Ok(Self { original })
    }
}

impl Drop for InputMode {
    fn drop(&mut self) {
        // SAFETY: restaura o termios lido no enter.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original) };
    }
}

fn key_ready(timeout_ms: i32) -> Result<bool> {
    let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // SAFETY: um pollfd válido.
    let rc = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        bail!("poll: {err}");
    }
    Ok(rc > 0 && fd.revents & libc::POLLIN != 0)
}

#[cfg(test)]
mod tests {
    use super::{BTreeSet, DeleteContext, Estimate, Mode, Row, Selection, blocks, human_bytes, render, toggle_all};
    use crate::orphan::OrphanBackup;
    use std::collections::HashMap;

    #[test]
    fn frame_fills_the_terminal_without_scrolling_it() {
        let orphans: Vec<OrphanBackup> = (0..40)
            .map(|i| OrphanBackup {
                label: format!("2026-05-0{}T00:00:00Z", i % 9 + 1),
                subvols: vec![format!("@_backup_{i}")],
                bases: vec!["@".to_string()],
                created: "2026-05-01 00:00:00".to_string(),
                backed_up: None,
            })
            .collect();
        let labels = HashMap::new();
        let mode = Mode::Delete { purge: false, trash_days: 15 };
        let ctx = DeleteContext { groups: &[], kernel_labels: &labels, origins: &HashMap::new(), orphans: &orphans, mode, purge_due: &[], recommended: None };
        let rows: Vec<Row> = (0..orphans.len()).map(Row::Orphan).collect();
        let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 39, offset: 0 };
        for height in [12u16, 24, 40] {
            let frame = render(&ctx, &rows, &mut sel, &Estimate::Pending, (height, 100));
            assert_eq!(frame.matches('\n').count() + 1, height as usize, "altura {height}");
            assert!(!frame.ends_with('\n'));
            assert!(frame.contains("SnapGroup"));
        }
    }

    #[test]
    fn freed_text_names_each_kind_and_its_destination() {
        let labels = HashMap::new();
        let orphans = vec![OrphanBackup {
            label: "x".to_string(),
            subvols: vec!["@_backup_x".to_string()],
            bases: vec!["@".to_string()],
            created: String::new(),
            backed_up: None,
        }];
        let mode = Mode::Delete { purge: false, trash_days: 15 };
        let mut ctx = DeleteContext { groups: &[], kernel_labels: &labels, origins: &HashMap::new(), orphans: &orphans, mode, purge_due: &[], recommended: None };
        let sel = Selection {
            groups: [0, 1].into_iter().collect(),
            orphans: [0].into_iter().collect(),
            cursor: 0,
            offset: 0,
        };
        let gib = 1u64 << 30;
        assert_eq!(
            super::freed_text(&ctx, &sel, 8 * gib, 2 * gib, gib),
            "libera 8.0 GiB agora · 2.0 GiB não fixos + 1.0 GiB fixos no purge da lixeira"
        );
        assert_eq!(
            super::freed_text(&ctx, &sel, 8 * gib, 0, gib),
            "libera 8.0 GiB agora · 1.0 GiB fixos no purge da lixeira"
        );
        ctx.mode = Mode::Delete { purge: true, trash_days: 15 };
        assert_eq!(
            super::freed_text(&ctx, &sel, 8 * gib, 2 * gib, gib),
            "libera 8.0 GiB backups + 2.0 GiB não fixos + 1.0 GiB fixos agora"
        );
    }

    fn trashed_group(id: i64) -> crate::group::Group {
        crate::group::Group {
            id,
            members: vec![crate::group::Member {
                config: "root".to_string(),
                snapshot: crate::snapper::Snapshot {
                    number: 1,
                    kind: "single".to_string(),
                    date: "2026-07-10 20:50:00".to_string(),
                    user: "root".to_string(),
                    description: format!("Checkpoint {id}"),
                    cleanup: String::new(),
                    userdata: None,
                },
            }],
        }
    }

    #[test]
    fn delete_screen_names_the_fixed_and_not_fixed_keys() {
        let mut not_fixed = trashed_group(2);
        not_fixed.members[0].snapshot.userdata = Some(serde_json::json!({"snapgroup-id": "2", "snapgroup-auto": "1"}));
        let mut fixed = trashed_group(1);
        fixed.members[0].snapshot.userdata = Some(serde_json::json!({"snapgroup-id": "1", "snapgroup-auto": "0"}));
        let groups = vec![not_fixed, fixed];
        let labels = HashMap::new();
        let rows: Vec<Row> = (0..groups.len()).map(Row::Group).collect();
        let mode = Mode::Delete { purge: false, trash_days: 15 };
        let ctx = DeleteContext { groups: &groups, kernel_labels: &labels, origins: &HashMap::new(), orphans: &[], mode, purge_due: &[], recommended: None };
        let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
        let frame = render(&ctx, &rows, &mut sel, &Estimate::Pending, (20, 120));
        assert!(frame.contains("n não fixos") && frame.contains("f fixos"));
        assert!(!frame.contains("automáticos"));
    }

    #[test]
    fn trash_screen_fills_the_terminal_and_names_its_keys() {
        let groups = vec![trashed_group(1), trashed_group(2)];
        let due = vec![
            super::PurgeDue { label: "em ~3d".to_string(), expired: false },
            super::PurgeDue { label: "vencida".to_string(), expired: true },
        ];
        let labels = HashMap::new();
        let rows: Vec<Row> = (0..groups.len()).map(Row::Group).collect();
        for (mode, enter) in [(Mode::TrashRestore, "enter restaura"), (Mode::TrashPurge, "enter revisa")] {
            let ctx = DeleteContext { groups: &groups, kernel_labels: &labels, origins: &HashMap::new(), orphans: &[], mode, purge_due: &due, recommended: None };
            let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
            let frame = render(&ctx, &rows, &mut sel, &Estimate::Pending, (20, 120));
            assert_eq!(frame.matches('\n').count() + 1, 20);
            assert!(frame.contains("Purga") && frame.contains("vencida"));
            assert!(frame.contains("v vencidos") && frame.contains(enter) && frame.contains("esc volta"));
            assert_eq!(frame.contains("▪ Espaço"), mode == Mode::TrashPurge);
        }
    }

    #[test]
    fn origin_column_shows_when_wide_and_leaves_before_the_name_starves() {
        let groups = vec![trashed_group(1), trashed_group(2)];
        let labels = HashMap::new();
        let origins = HashMap::from([(1, "pacman ↑3".to_string()), (2, "manual".to_string())]);
        let rows: Vec<Row> = (0..groups.len()).map(Row::Group).collect();
        let ctx = DeleteContext {
            groups: &groups,
            kernel_labels: &labels,
            origins: &origins,
            orphans: &[],
            mode: Mode::Delete { purge: false, trash_days: 15 },
            purge_due: &[], recommended: None,
        };
        let sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
        let (wide, _) = super::list_lines(&ctx, &rows, &sel, 120);
        assert!(wide[1].contains("Origem"));
        assert!(wide[2].contains("Checkpoint 1   pacman ↑3"));
        assert!(wide[3].contains("manual"));
        // Aqui o Nome caberia, mas ficaria com menos de 10 ao lado da Origem.
        let (narrow, _) = super::list_lines(&ctx, &rows, &sel, 50);
        assert!(!narrow[1].contains("Origem"));
        assert!(!narrow[2].contains("pacman"));
    }

    #[test]
    fn toggle_all_marks_then_clears() {
        let mut set: BTreeSet<usize> = [1].into_iter().collect();
        toggle_all(&mut set, 0..3);
        assert_eq!(set, [0, 1, 2].into_iter().collect());
        toggle_all(&mut set, 0..3);
        assert!(set.is_empty());
    }

    #[test]
    fn bar_blocks_use_eighths() {
        assert_eq!(blocks(0), "");
        assert_eq!(blocks(9), "█▏");
        assert_eq!(blocks(16), "██");
    }

    #[test]
    fn bytes_read_as_gib_or_mib() {
        assert_eq!(human_bytes(17 << 30), "17.0 GiB");
        assert_eq!(human_bytes(300 << 20), "300 MiB");
    }

    /// 2 na lixeira, 2 órfãos, um não fixo e um fixo, com o recomendado marcado.
    fn space_screen(check: impl Fn(&DeleteContext<'_>, &[Row], &mut Selection)) {
        let mut groups: Vec<crate::group::Group> = (1..=5).map(trashed_group).collect();
        groups[0].members[0].snapshot.userdata = Some(serde_json::json!({"snapgroup-auto": "0"}));
        groups[2].members[0].snapshot.userdata = Some(serde_json::json!({"snapgroup-auto": "1"}));
        groups[3].members[0].snapshot.userdata = Some(serde_json::json!({"snapgroup-auto": "0"}));
        let orphans: Vec<OrphanBackup> = (1..=2)
            .map(|i| OrphanBackup {
                label: format!("2026-05-0{i}T00:00:00Z"),
                subvols: vec![format!("@_backup_{i}")],
                bases: vec!["@".to_string()],
                created: format!("2026-05-0{i} 00:00:00"),
                backed_up: None,
            })
            .collect();
        let due = [("em ~3d", false), ("vencida", true)]
            .map(|(label, expired)| super::PurgeDue { label: label.to_string(), expired });
        let plan = super::DeletePlan { groups: vec![0, 1, 2, 4], orphans: vec![1] };
        let ctx = DeleteContext {
            groups: &groups,
            kernel_labels: &HashMap::new(),
            origins: &HashMap::new(),
            orphans: &orphans,
            mode: Mode::Space { trashed: 2, snapper: 1 },
            purge_due: &due,
            recommended: Some(&plan),
        };
        let mut sel = Selection { groups: BTreeSet::new(), orphans: BTreeSet::new(), cursor: 0, offset: 0 };
        sel.mark(&plan);
        check(&ctx, &super::plan_rows(&ctx), &mut sel);
    }

    #[test]
    fn space_cursor_walks_the_lines_in_the_order_they_show() {
        space_screen(|ctx, rows, sel| {
            assert_eq!(rows.len(), 7);
            let mut last = 0;
            for cursor in 0..rows.len() {
                sel.cursor = cursor;
                let (lines, at) = super::list_lines(ctx, rows, sel, 100);
                assert!(at > last, "item {cursor} na linha {at}, depois da {last}");
                let line = console::strip_ansi_codes(&lines[at]).into_owned();
                let name = match rows[cursor] {
                    Row::Group(i) => format!("Checkpoint {}", i + 1),
                    Row::Orphan(i) => format!("2026-05-0{} 00:00", i + 1),
                };
                assert!(line.trim_start().starts_with('>') && line.contains(&name), "{line}");
                assert_eq!(line.contains('■'), sel.has(rows[cursor]), "{line}");
                last = at;
            }
        });
    }

    #[test]
    fn space_screen_fits_and_says_there_is_no_undo() {
        space_screen(|ctx, rows, sel| {
            let gib = 1u64 << 30;
            let est = Estimate::Ready {
                trash: 81 * gib,
                orphans: 21 * gib,
                auto: 96 * gib,
                fixed: 88 * gib,
                snapper: 38 * gib,
                metadata: 5 * gib,
                scanned: 900 * gib,
            };
            let frame = render(ctx, rows, sel, &est, (30, 80));
            let text = console::strip_ansi_codes(&frame).into_owned();
            assert_eq!(text.matches('\n').count() + 1, 30);
            for line in text.lines() {
                assert!(line.chars().count() <= 80, "{line}");
            }
            assert!(text.contains("não dá para desfazer") && text.contains("5 de 7 itens marcados pela recomendação"));
            assert!(text.contains("l lixeira") && text.contains("s Snapper") && text.contains("38 Snapper") && text.contains("r recomendados"));
            assert!(super::summary_text(ctx, sel, &est).ends_with("agora · não dá para desfazer"));
        });
    }

    #[test]
    fn space_trash_tells_the_fixed_ones_and_the_days_left() {
        space_screen(|ctx, rows, sel| {
            let (lines, _) = super::list_lines(ctx, rows, sel, 80);
            let lines: Vec<String> = lines.iter().map(|l| console::strip_ansi_codes(l).into_owned()).collect();
            let line = |name: &str| lines.iter().find(|l| l.contains(name)).unwrap();
            assert!(line("Checkpoint 1").contains("fixo") && line("Checkpoint 1").contains("em ~3d"));
            assert!(line("Checkpoint 2").contains("vencida"));
            assert!(!line("Checkpoint 3").contains("fixo") && !line("Checkpoint 5").contains("fixo"));
            // A coluna Purga é só da lixeira.
            assert_eq!(lines.iter().filter(|l| l.contains("Purga")).count(), 1);
        });
    }

    #[test]
    fn direct_confirmation_starts_on_no_and_counts_what_leaves() {
        space_screen(|ctx, _, sel| {
            let gib = 1u64 << 30;
            let est =
                Estimate::Ready { trash: 81 * gib, orphans: 17 * gib, auto: 22 * gib, fixed: 0, snapper: 5 * gib, metadata: 0, scanned: 900 * gib };
            let plain = |est: &Estimate, at| {
                console::strip_ansi_codes(&super::confirm_lines(ctx, sel, est, at).join("\n")).into_owned()
            };
            assert_eq!(super::ANSWERS[0].0, super::Answer::No);
            let text = plain(&est, 0);
            assert!(text.contains("Apagar de vez os 5 recomendados?  libera 125.0 GiB"), "{text}");
            assert!(text.contains("> Não      Sim") && text.contains("não dá para desfazer"), "{text}");
            assert!(text.contains("81.0 GiB   2 itens, 1 fixo") && text.contains("22.0 GiB   1 item"), "{text}");
            assert!(text.contains("outros do Snapper      5.0 GiB   1 item"), "{text}");
            assert!(text.lines().all(|l| l.chars().count() <= 60), "{text}");
            let text = plain(&Estimate::Pending, 1);
            assert!(text.contains("calculando") && text.contains("> Sim") && !text.contains("GiB"), "{text}");
        });
    }

    #[test]
    fn space_review_lists_every_marked_item_and_nothing_else() {
        space_screen(|ctx, _, sel| {
            let titles: Vec<String> = super::review(ctx, sel).into_iter().map(|c| c.title).collect();
            assert_eq!(titles.len(), 5);
            assert!(titles.iter().all(|t| !t.contains("Checkpoint 4") && !t.contains("2026-05-01")));
        });
    }
}
