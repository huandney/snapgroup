//! Tela do `snapg space`: para onde foi o disco, o que vale apagar e o que
//! libera mais. A lista que apaga é a do `delete` (`Mode::Space`).

use crate::ui::delete::human_bytes;
use crate::ui::snapshots::count_text;
use crate::ui::term::{
    CONTENT_INDENT, PAGE_INDENT, app_header, clear_screen, ellipsize, mark_content, result, result_section,
    stdout_is_tty, title,
};
use anyhow::{Context, Result};
use console::{Key, Term, style};

/// Não fixos que a recomendação deixa, no máximo, em cada fila (save e pacman).
pub(crate) const KEEP_NEWEST: usize = 5;
/// Idade a partir da qual vale recomendar: backups órfãos, saves não fixos e o
/// que o snap-pac deixou.
pub(crate) const OLD_DAYS: i64 = 30;

const BAR_MAX: usize = 72;
const LABEL_COL: usize = 20;
const SIZE_COL: usize = 10;
const TAG_COL: usize = 8;
const DATE_COL: usize = 10;
/// Abaixo disto a coluna de detalhe quebraria a linha.
const DETAIL_MIN_WIDTH: usize = 72;
const TOP_ITEMS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    System,
    Trash,
    Orphan,
    Auto,
    Fixed,
    /// Do Snapper, sem marca do snapgroup: snap-pac e avulsos.
    Snapper,
    Other,
    Metadata,
    /// De subvolumes já apagados, que o btrfs devolve aos poucos.
    Freeing,
}

/// Uma fatia do disco. `bytes` conta só o que as fatias anteriores ainda não
/// liberaram, para a soma fechar com o total.
pub(crate) struct Slice {
    pub kind: Kind,
    pub bytes: u64,
    pub count: usize,
}

/// Um checkpoint ou backup e o que ele libera apagado sozinho.
pub(crate) struct Item {
    pub kind: Kind,
    pub name: String,
    pub date: String,
    pub bytes: u64,
}

pub(crate) struct Report {
    pub total: u64,
    pub free: u64,
    pub slices: Vec<Slice>,
    /// Lixeira, órfãos, não fixos e do Snapper que vale apagar, nessa ordem.
    pub recommended: Vec<Slice>,
    /// Saves e checkpoints do pacman não fixos que a recomendação deixa.
    pub kept: (usize, usize),
    /// Fixos antigos fora da lixeira, e o que sairia a mais com eles.
    pub old_fixed: (usize, u64),
    /// Fixos entre os recomendados: só os que já estão na lixeira.
    pub trashed_fixed: usize,
    /// Boot por um snapshot: nada é recomendado daqui.
    pub rescue: bool,
    pub items: Vec<Item>,
}

pub(crate) fn print_disk(total: u64, free: u64) {
    if stdout_is_tty() {
        clear_screen();
    }
    app_header();
    println!("\n{}", disk_line(total, free));
    mark_content();
}

/// Barra vazia e aviso enquanto a leitura roda, apagados por `clear_reading`.
/// Fora de um terminal não há o que apagar depois: nada é impresso.
pub(crate) fn print_reading() {
    if stdout_is_tty() {
        print_placeholder("lendo o disco para separar o espaço por tipo…");
    }
}

pub(crate) fn clear_reading() {
    if stdout_is_tty() {
        let _ = Term::stdout().clear_last_lines(2);
    }
}

/// Sem a leitura do disco: o motivo e a recomendação, só com as contagens.
pub(crate) fn print_unavailable(error: &anyhow::Error, report: &Report) {
    print_placeholder(&format!("divisão indisponível: {error:#}"));
    for line in advice_lines(report, false, width()) {
        println!("{line}");
    }
}

/// Itens que não deu para ler: fora da divisão, da recomendação e da lista.
pub(crate) fn print_skipped(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let text = format!("{} de fora: {}", count_text(names.len(), "ilegível", "ilegíveis"), names.join(", "));
    println!("\n{CONTENT_INDENT}{} {}", style("!").yellow().bold(), ellipsize(&text, width().saturating_sub(2)));
}

pub(crate) fn print_report(report: &Report) {
    for line in report_lines(report, width()) {
        println!("{line}");
    }
}

/// O que fazer depois do relatório.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Next {
    /// Confirmar os recomendados, sem passar pela lista.
    Recommended,
    /// Abrir a lista sem nada marcado.
    List,
    Quit,
}

/// Espera a decisão depois do relatório. Sem terminal nas duas pontas não há
/// quem responda, e o comando só imprime.
pub(crate) fn wait_choice(recommends: bool) -> Result<Next> {
    let term = Term::stdout();
    if !term.is_term() || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(Next::Quit);
    }
    let keys = if recommends { "enter apaga os recomendados · e escolhe item por item" } else { "enter escolhe item por item" };
    println!("\n{CONTENT_INDENT}{}", style(format!("{keys} · esc sai")).dim());
    loop {
        match term.read_key().context("ler tecla")? {
            Key::Enter if recommends => return Ok(Next::Recommended),
            Key::Enter | Key::Char('e') => return Ok(Next::List),
            Key::Escape | Key::Char('q') => return Ok(Next::Quit),
            _ => continue,
        }
    }
}

/// "apagando 12 de 38" ao vivo: cada checkpoint leva algumas chamadas ao
/// Snapper, e dezenas deles passam de um minuto.
pub(crate) struct Progress {
    bar: Option<indicatif::ProgressBar>,
    total: usize,
    current: std::cell::Cell<usize>,
}

impl Progress {
    pub(crate) fn start(total: usize) -> Self {
        let bar = stdout_is_tty().then(|| crate::ui::term::spinner("apagando…".to_string()));
        Self { bar, total, current: std::cell::Cell::new(0) }
    }

    pub(crate) fn step(&self) {
        self.current.set(self.current.get() + 1);
        if let Some(bar) = &self.bar {
            bar.set_message(format!("apagando {} de {}", self.current.get(), self.total));
        }
    }

    pub(crate) fn finish(self) {
        if let Some(bar) = self.bar {
            bar.finish_and_clear();
        }
    }
}

pub(crate) fn print_deleted(trash: usize, orphans: usize, autos: usize, fixed: usize, snapper: usize) {
    let total = trash + orphans + autos + fixed + snapper;
    if total == 0 {
        return;
    }
    let mut parts = Vec::new();
    if trash > 0 {
        parts.push(format!("{trash} da lixeira"));
    }
    if orphans > 0 {
        parts.push(count_text(orphans, "backup órfão", "backups órfãos"));
    }
    if autos > 0 {
        parts.push(count_text(autos, "não fixo", "não fixos"));
    }
    if fixed > 0 {
        parts.push(count_text(fixed, "fixo", "fixos"));
    }
    if snapper > 0 {
        parts.push(format!("{snapper} do Snapper"));
    }
    result_section("Apagado");
    result(format_args!("{} {}", count_text(total, "item", "itens"), style(format!("· {}", parts.join(", "))).dim()));
}

/// Colunas úteis. Fora de um terminal o `console` responde 80.
fn width() -> usize {
    (Term::stdout().size().1 as usize).saturating_sub(CONTENT_INDENT.len()).max(20)
}

fn print_placeholder(text: &str) {
    let width = width();
    println!("{CONTENT_INDENT}{}", style("░".repeat(bar_cells(width))).dim());
    // Cortado em uma linha: `clear_reading` conta com isso.
    println!("{CONTENT_INDENT}{}", style(ellipsize(text, width)).dim());
}

fn bar_cells(width: usize) -> usize {
    width.saturating_sub(2).min(BAR_MAX)
}

fn disk_line(total: u64, free: u64) -> String {
    let free_text = format!("{} livres", human_bytes(free));
    let free_text = if free < total / 10 { style(free_text).red() } else { style(free_text) };
    let used = (total.saturating_sub(free) as f64 / total.max(1) as f64 * 100.0).round();
    format!(
        "{PAGE_INDENT}{}  {free_text} {}",
        title("▪ Disco"),
        style(format!("de {} · {used}% usado", human_bytes(total))).dim()
    )
}

fn report_lines(report: &Report, width: usize) -> Vec<String> {
    let mut out: Vec<String> = freeing_line(report).into_iter().collect();
    out.push(format!("{CONTENT_INDENT}{}", bar(&report.slices, report.total, bar_cells(width))));
    out.push(String::new());
    let shown = report.slices.iter().filter(|s| s.bytes > 0 || s.count > 0);
    out.extend(shown.map(|s| slice_line(s, detail(s), width)));

    let held: u64 = report.slices.iter().filter(|s| is_snapshot(s.kind)).map(|s| s.bytes).sum();
    let any_snapshot = report.slices.iter().any(|s| is_snapshot(s.kind) && s.count > 0);
    if any_snapshot {
        out.push(format!("{CONTENT_INDENT}{}", style("─".repeat(2 + LABEL_COL + SIZE_COL)).dim()));
        out.push(format!(
            "{CONTENT_INDENT}{:<label$}{:>SIZE_COL$}",
            "preso em snapshots",
            human_bytes(held),
            label = 2 + LABEL_COL
        ));
    } else {
        out.push(String::new());
        out.push(format!("{CONTENT_INDENT}{}", style("nenhum espaço preso em snapshots").dim()));
    }
    if any_snapshot || report.rescue {
        out.extend(advice_lines(report, true, width));
    }
    out.extend(top_lines(&report.items, width));
    out
}

/// Quanto ainda volta e onde o espaço livre vai parar.
fn freeing_line(report: &Report) -> Option<String> {
    let bytes = report.slices.iter().find(|s| s.kind == Kind::Freeing)?.bytes;
    // Menos de 1 MiB apareceria como "0 MiB".
    if bytes < 1 << 20 {
        return None;
    }
    Some(format!(
        "{CONTENT_INDENT}{} {}",
        paint(&format!("{} sendo liberados", human_bytes(bytes)), Kind::Freeing),
        style(format!("· vai a {} livres", human_bytes(report.free + bytes))).dim()
    ))
}

fn is_snapshot(kind: Kind) -> bool {
    !matches!(kind, Kind::System | Kind::Metadata | Kind::Freeing)
}

/// Barra do disco inteiro. Cada fatia vai até a soma acumulada arredondada,
/// então os arredondamentos não se somam; a que não daria uma célula ganha uma.
fn bar(slices: &[Slice], total: u64, cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let mut sum = 0;
    for slice in slices.iter().filter(|s| s.bytes > 0) {
        sum += slice.bytes;
        let end = (sum as f64 / total.max(1) as f64 * cells as f64).round() as usize;
        let len = end.saturating_sub(used).max(1).min(cells - used);
        used += len;
        out.push_str(&paint(&"█".repeat(len), slice.kind));
    }
    out + &style("░".repeat(cells - used)).dim().to_string()
}

fn slice_line(slice: &Slice, detail: String, width: usize) -> String {
    let base = format!(
        "{CONTENT_INDENT}{} {:<LABEL_COL$}{:>SIZE_COL$}",
        paint("■", slice.kind),
        label(slice.kind),
        human_bytes(slice.bytes)
    );
    if detail.is_empty() || width < DETAIL_MIN_WIDTH {
        return base;
    }
    let room = width.saturating_sub(2 + LABEL_COL + SIZE_COL + 3);
    format!("{base}   {}", style(ellipsize(&detail, room)).dim())
}

fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::System => "sistema atual",
        Kind::Trash => "lixeira",
        Kind::Orphan => "backups órfãos",
        Kind::Auto => "não fixos",
        Kind::Fixed => "fixos",
        Kind::Snapper => "outros do Snapper",
        Kind::Other => "restos de restore",
        Kind::Metadata => "metadados",
        Kind::Freeing => "sendo liberado",
    }
}

fn detail(slice: &Slice) -> String {
    let n = slice.count;
    match slice.kind {
        Kind::System => String::new(),
        Kind::Trash | Kind::Auto | Kind::Fixed if n == 1 => "1 checkpoint".to_string(),
        Kind::Trash | Kind::Auto | Kind::Fixed => format!("{n} checkpoints"),
        Kind::Orphan if n == 1 => "1 restore antigo".to_string(),
        Kind::Orphan => format!("{n} restores antigos"),
        Kind::Snapper => format!("{n} que o snapgroup não fez"),
        Kind::Other => format!("{n}, com o Regret"),
        Kind::Metadata => "reservados pelo btrfs".to_string(),
        Kind::Freeing => format!("{}, o btrfs termina sozinho", count_text(n, "subvolume", "subvolumes")),
    }
}

fn paint(text: &str, kind: Kind) -> String {
    match kind {
        Kind::System => text.to_string(),
        Kind::Trash => style(text).color256(crate::ui::delete::TRASH_COLOR).to_string(),
        // As três cores da barra do `delete`.
        Kind::Orphan => style(text).yellow().to_string(),
        Kind::Auto => style(text).cyan().to_string(),
        Kind::Fixed => style(text).color256(crate::ui::delete::FIXED_COLOR).to_string(),
        Kind::Snapper => style(text).color256(crate::ui::delete::SNAPPER_COLOR).to_string(),
        Kind::Other => style(text).color256(66).to_string(),
        Kind::Metadata => style(text).dim().to_string(),
        Kind::Freeing => style(text).green().to_string(),
    }
}

fn top_lines(items: &[Item], width: usize) -> Vec<String> {
    // Menos de 1 MiB apareceria como "0 MiB": não ajuda a escolher.
    let mut top: Vec<&Item> = items.iter().filter(|i| i.bytes >= 1 << 20).collect();
    if top.is_empty() {
        return Vec::new();
    }
    top.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    top.truncate(TOP_ITEMS);

    let fixed = 2 + TAG_COL + 2 + DATE_COL + 1 + SIZE_COL;
    let longest = top.iter().map(|i| i.name.chars().count()).max().unwrap_or(0);
    let name_col = longest.min(width.saturating_sub(fixed).max(8));
    let mut out = vec![
        String::new(),
        format!("{PAGE_INDENT}{}  {}", title("▪ Maiores"), style("o que cada um libera sozinho").dim()),
    ];
    out.extend(top.iter().map(|i| {
        format!(
            "{CONTENT_INDENT}{} {}{:<name_col$}  {} {:>SIZE_COL$}",
            paint("■", i.kind),
            style(format!("{:<TAG_COL$}", tag(i.kind))).dim(),
            ellipsize(&i.name, name_col),
            style(format!("{:<DATE_COL$}", i.date)).dim(),
            human_bytes(i.bytes)
        )
    }));
    out
}

fn tag(kind: Kind) -> &'static str {
    match kind {
        Kind::Trash => "lixeira",
        Kind::Orphan => "órfão",
        Kind::Fixed => "fixo",
        Kind::Snapper => "snapper",
        _ => "",
    }
}

/// O total e uma linha por tipo, com o motivo. `sized` = a leitura do disco deu
/// certo; sem ela, só as contagens.
fn advice_lines(report: &Report, sized: bool, width: usize) -> Vec<String> {
    let heading = title("▪ Recomendado");
    if report.rescue {
        let mut out = vec![String::new(), format!("{PAGE_INDENT}{heading}  reinicie no sistema normal para limpar")];
        out.extend(
            ["O sistema foi iniciado por um snapshot, e daqui os checkpoints", "aparecem sem o /: apagar deixaria cada um pela metade."]
                .map(|text| format!("{CONTENT_INDENT}{}", style(ellipsize(text, width)).dim())),
        );
        return out;
    }
    let shown: Vec<&Slice> = report.recommended.iter().filter(|s| s.count > 0).collect();
    if shown.is_empty() {
        let text = style("nada a apagar: restam fixos, recentes e o último save").dim();
        let mut out = vec![String::new(), format!("{PAGE_INDENT}{heading}  {text}")];
        out.extend(old_fixed_line(report, sized, width));
        return out;
    }
    if !sized {
        let mut out = vec![String::new(), format!("{PAGE_INDENT}{heading}  {}", style("sem os tamanhos").dim())];
        out.extend(shown.iter().map(|s| {
            let text = format!("{:<LABEL_COL$}{}", label(s.kind), reason(s, report));
            format!("{CONTENT_INDENT}{} {}", paint("■", s.kind), ellipsize(&text, width.saturating_sub(2)))
        }));
        return out;
    }
    let total: u64 = shown.iter().map(|s| s.bytes).sum();
    let promise = if report.trashed_fixed == 0 { ", sem tocar nos fixos" } else { "" };
    let mut out = vec![
        String::new(),
        format!("{PAGE_INDENT}{heading}  apagar libera {}{}", human_bytes(total), style(promise).dim()),
    ];
    out.extend(shown.iter().map(|s| slice_line(s, reason(s, report), width)));
    out.extend(old_fixed_line(report, sized, width));
    out
}

/// Os fixos nunca entram na recomendação, mas é bom saber quanto seguram.
fn old_fixed_line(report: &Report, sized: bool, width: usize) -> Option<String> {
    let (count, bytes) = report.old_fixed;
    if count == 0 || !sized {
        return None;
    }
    let text = format!(
        "de fora: {} com mais de {OLD_DAYS} dias, {}; só saem se você marcar",
        count_text(count, "fixo", "fixos"),
        human_bytes(bytes)
    );
    Some(format!("{CONTENT_INDENT}{}", style(ellipsize(&text, width)).dim()))
}

fn reason(slice: &Slice, report: &Report) -> String {
    let trashed_fixed = report.trashed_fixed;
    let n = slice.count;
    match slice.kind {
        Kind::Trash if trashed_fixed > 0 => format!(
            "{}, {}",
            count_text(n, "já descartado", "já descartados"),
            count_text(trashed_fixed, "fixo", "fixos")
        ),
        Kind::Trash => count_text(n, "checkpoint já descartado", "checkpoints já descartados"),
        Kind::Orphan => format!("{n} com mais de {OLD_DAYS} dias"),
        Kind::Snapper => format!("{n} do snap-pac, mais de {OLD_DAYS} dias"),
        _ => {
            let (saves, pacman) = report.kept;
            format!("{}; ficam {} e {pacman} pacman", count_text(n, "antigo", "antigos"), count_text(saves, "save", "saves"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, Kind, Report, Slice, advice_lines, bar, report_lines};

    const GIB: u64 = 1 << 30;

    fn slice(kind: Kind, gib: u64, count: usize) -> Slice {
        Slice { kind, bytes: gib * GIB, count }
    }

    fn item(kind: Kind, name: &str, gib: u64) -> Item {
        Item { kind, name: name.to_string(), date: "2026-11-09".to_string(), bytes: gib * GIB }
    }

    fn full_report() -> Report {
        Report {
            total: 478 * GIB,
            free: 6 * GIB,
            slices: vec![
                slice(Kind::System, 181, 0),
                slice(Kind::Trash, 39, 9),
                slice(Kind::Orphan, 21, 1),
                slice(Kind::Auto, 96, 31),
                slice(Kind::Snapper, 4, 55),
                slice(Kind::Fixed, 108, 19),
                slice(Kind::Other, 1, 2),
                slice(Kind::Metadata, 22, 0),
            ],
            items: vec![
                item(Kind::Auto, "Checkpoint 2026-12-03 08:41", 6),
                item(Kind::Fixed, &"nome bem comprido ".repeat(8), 31),
                item(Kind::Trash, "c", 5),
                item(Kind::Orphan, "@ @home", 12),
                item(Kind::Fixed, "d", 4),
                item(Kind::Fixed, "sexto", 3),
                item(Kind::Fixed, "vazio", 0),
            ],
            recommended: vec![slice(Kind::Trash, 39, 9), slice(Kind::Orphan, 0, 0), slice(Kind::Auto, 84, 26), slice(Kind::Snapper, 3, 51)],
            kept: (1, 5),
            old_fixed: (17, 101 * GIB),
            trashed_fixed: 0,
            rescue: false,
        }
    }

    fn plain(report: &Report, width: usize) -> Vec<String> {
        report_lines(report, width).iter().map(|l| console::strip_ansi_codes(l).into_owned()).collect()
    }

    #[test]
    fn every_line_fits_the_terminal() {
        let mut fixed = full_report();
        fixed.trashed_fixed = 3;
        let mut rescue = full_report();
        rescue.rescue = true;
        let mut freeing = full_report();
        freeing.slices.push(slice(Kind::Freeing, 199, 1253));
        for columns in [60, 75, 80, 120] {
            for report in [&full_report(), &fixed, &rescue, &freeing] {
                let unsized_lines = advice_lines(report, false, columns - 3);
                let unsized_lines = unsized_lines.iter().map(|l| console::strip_ansi_codes(l).into_owned());
                for line in plain(report, columns - 3).into_iter().chain(unsized_lines) {
                    assert!(line.chars().count() <= columns, "{columns}: {line}");
                }
            }
        }
    }

    #[test]
    fn fixed_in_the_trash_are_counted_and_the_promise_leaves() {
        let mut report = full_report();
        report.trashed_fixed = 3;
        let text = plain(&report, 77).join("\n");
        assert!(text.contains("9 já descartados, 3 fixos") && !text.contains("sem tocar nos fixos"), "{text}");
    }

    #[test]
    fn rescue_boot_recommends_nothing() {
        let mut report = full_report();
        report.rescue = true;
        let text = plain(&report, 77).join("\n");
        assert!(text.contains("reinicie no sistema normal") && !text.contains("apagar libera"), "{text}");
    }

    #[test]
    fn without_the_disk_reading_the_reasons_stay_without_sizes() {
        let lines = advice_lines(&full_report(), false, 77);
        let text = console::strip_ansi_codes(&lines.join("\n")).into_owned();
        assert!(text.contains("9 checkpoints já descartados") && text.contains("26 antigos"), "{text}");
        assert!(!text.contains("GiB") && !text.contains("MiB"));
    }

    #[test]
    fn space_being_freed_has_its_own_row_and_the_final_total() {
        let mut report = full_report();
        assert!(!plain(&report, 77).join("\n").contains("liberado"));
        report.slices.push(slice(Kind::Freeing, 99, 253));
        let lines = plain(&report, 77);
        assert_eq!(lines[0].trim(), "99.0 GiB sendo liberados · vai a 105.0 GiB livres");
        let text = lines.join("\n");
        assert!(text.contains("99.0 GiB   253 subvolumes, o btrfs termina sozinho"), "{text}");
        assert!(text.contains("preso em snapshots     269.0 GiB"), "{text}");
        // Subvolumes na fila que não seguram dados: só a linha da lista.
        report.slices.last_mut().unwrap().bytes = 0;
        assert!(!plain(&report, 77).join("\n").contains("vai a"));
    }

    #[test]
    fn held_space_sums_only_the_snapshots() {
        let text = plain(&full_report(), 77).join("\n");
        assert!(text.contains("preso em snapshots     269.0 GiB"), "{text}");
        assert!(text.contains("1 restore antigo") && text.contains("31 checkpoints"));
    }

    #[test]
    fn recommendation_gives_the_total_and_the_reasons() {
        let mut report = full_report();
        let text = plain(&report, 77).join("\n");
        assert!(text.contains("▪ Recomendado  apagar libera 126.0 GiB, sem tocar nos fixos"), "{text}");
        assert!(text.contains("9 checkpoints já descartados") && text.contains("26 antigos; ficam 1 save e 5 pacman"));
        assert!(text.contains("51 do snap-pac, mais de 30 dias"), "{text}");
        assert!(text.contains("de fora: 17 fixos com mais de 30 dias, 101.0 GiB; só saem se você marcar"), "{text}");
        assert!(!text.contains("0 com mais de 30 dias"));
        report.recommended.clear();
        assert!(plain(&report, 77).join("\n").contains("nada a apagar"));
    }

    #[test]
    fn top_items_are_the_five_biggest_in_order() {
        let lines = plain(&full_report(), 77);
        let start = lines.iter().position(|l| l.contains("Maiores")).unwrap() + 1;
        let sizes: Vec<&str> = lines[start..start + 5].iter().map(|l| l.split_whitespace().rev().nth(1).unwrap()).collect();
        assert_eq!(sizes, ["31.0", "12.0", "6.0", "5.0", "4.0"]);
        assert!(!lines.join("\n").contains("sexto"));
    }

    #[test]
    fn without_snapshots_nothing_is_recommended() {
        let report = Report {
            total: 100 * GIB,
            free: 58 * GIB,
            slices: vec![slice(Kind::System, 40, 0), slice(Kind::Trash, 0, 0), slice(Kind::Metadata, 2, 0)],
            items: Vec::new(),
            recommended: vec![slice(Kind::Trash, 0, 0)],
            kept: (0, 0),
            old_fixed: (0, 0),
            trashed_fixed: 0,
            rescue: false,
        };
        let text = plain(&report, 77).join("\n");
        assert!(text.contains("nenhum espaço preso em snapshots"));
        assert!(!text.contains("lixeira") && !text.contains("Recomendado") && !text.contains("Maiores"));
    }

    #[test]
    fn bar_always_fills_its_cells() {
        for cells in [3, 10, 72] {
            let drawn = bar(&full_report().slices, 478 * GIB, cells);
            assert_eq!(console::strip_ansi_codes(&drawn).chars().count(), cells);
        }
        // Fatia minúscula ainda aparece.
        let tiny = bar(&[slice(Kind::System, 1, 0)], 10_000 * GIB, 10);
        assert_eq!(console::strip_ansi_codes(&tiny), "█░░░░░░░░░");
    }
}
