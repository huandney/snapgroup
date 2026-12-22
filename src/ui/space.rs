//! Tela do `snapg space`: para onde foi o disco e o que libera mais. Só
//! imprime; apagar continua no `delete` e no `trash`.

use crate::ui::delete::human_bytes;
use crate::ui::term::{CONTENT_INDENT, PAGE_INDENT, app_header, clear_screen, ellipsize, stdout_is_tty, title};
use console::style;

const BAR_MAX: usize = 72;
const LABEL_COL: usize = 20;
const SIZE_COL: usize = 10;
const TAG_COL: usize = 8;
const DATE_COL: usize = 10;
/// Abaixo disto a coluna de detalhe quebraria a linha.
const DETAIL_MIN_WIDTH: usize = 66;
const TOP_ITEMS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    System,
    Trash,
    Orphan,
    Auto,
    Fixed,
    Other,
    Metadata,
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
    pub slices: Vec<Slice>,
    pub items: Vec<Item>,
    pub trash_days: u64,
    /// Subvolumes já apagados que o btrfs ainda está limpando.
    pub dying: usize,
}

pub(crate) fn print_disk(total: u64, free: u64) {
    if stdout_is_tty() {
        clear_screen();
    }
    app_header();
    println!("\n{}", disk_line(total, free));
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
        let _ = console::Term::stdout().clear_last_lines(2);
    }
}

pub(crate) fn print_unavailable(error: &anyhow::Error) {
    print_placeholder(&format!("divisão indisponível: {error:#}"));
}

pub(crate) fn print_report(report: &Report) {
    for line in report_lines(report, width()) {
        println!("{line}");
    }
}

/// Colunas úteis. Fora de um terminal o `console` responde 80.
fn width() -> usize {
    (console::Term::stdout().size().1 as usize).saturating_sub(CONTENT_INDENT.len()).max(20)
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
    let mut out = vec![format!("{CONTENT_INDENT}{}", bar(&report.slices, report.total, bar_cells(width))), String::new()];
    let shown = report.slices.iter().filter(|s| s.bytes > 0 || s.count > 0);
    out.extend(shown.map(|s| slice_line(s, width)));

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
    if report.dying > 0 {
        let text = format!("o btrfs ainda está apagando {} subvolume(s): o espaço deles está em metadados", report.dying);
        out.push(format!("{CONTENT_INDENT}{}", style(ellipsize(&text, width)).dim()));
    }
    out.extend(top_lines(&report.items, width));
    out.extend(clean_lines(report, width));
    out
}

fn is_snapshot(kind: Kind) -> bool {
    !matches!(kind, Kind::System | Kind::Metadata)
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

fn slice_line(slice: &Slice, width: usize) -> String {
    let base = format!(
        "{CONTENT_INDENT}{} {:<LABEL_COL$}{:>SIZE_COL$}",
        paint("■", slice.kind),
        label(slice.kind),
        human_bytes(slice.bytes)
    );
    let detail = detail(slice);
    if detail.is_empty() || width < DETAIL_MIN_WIDTH {
        return base;
    }
    format!("{base}   {}", style(detail).dim())
}

fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::System => "sistema atual",
        Kind::Trash => "lixeira",
        Kind::Orphan => "backups órfãos",
        Kind::Auto => "não fixos",
        Kind::Fixed => "fixos",
        Kind::Other => "outros snapshots",
        Kind::Metadata => "metadados",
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
        Kind::Other => "Regret e avulsos do Snapper".to_string(),
        Kind::Metadata => "reservados pelo btrfs".to_string(),
    }
}

fn paint(text: &str, kind: Kind) -> String {
    match kind {
        Kind::System => text.to_string(),
        Kind::Trash => style(text).color256(108).to_string(),
        // As três cores da barra do `delete`.
        Kind::Orphan => style(text).yellow().to_string(),
        Kind::Auto => style(text).cyan().to_string(),
        Kind::Fixed => style(text).color256(crate::ui::delete::FIXED_COLOR).to_string(),
        Kind::Other => style(text).color256(140).to_string(),
        Kind::Metadata => style(text).dim().to_string(),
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
        _ => "",
    }
}

/// Só os comandos que têm o que apagar.
fn clean_lines(report: &Report, width: usize) -> Vec<String> {
    let has = |kind| report.slices.iter().any(|s| s.kind == kind && s.count > 0);
    let mut hints = Vec::new();
    if has(Kind::Trash) {
        hints.push(("snapg trash", "lixeira: “Apagar de vez” libera na hora".to_string()));
    }
    let mut leaves = Vec::new();
    if has(Kind::Orphan) {
        leaves.push("órfãos saem na hora".to_string());
    }
    if has(Kind::Auto) || has(Kind::Fixed) {
        leaves.push(format!("checkpoints, após {} dias na lixeira", report.trash_days));
    }
    if !leaves.is_empty() {
        hints.push(("snapg delete", leaves.join("; ")));
    }
    if hints.is_empty() {
        return Vec::new();
    }
    let mut out = vec![String::new(), format!("{PAGE_INDENT}{}", title("▪ Limpar"))];
    out.extend(hints.iter().map(|(command, text)| {
        format!("{CONTENT_INDENT}{command:<15}{}", style(ellipsize(text, width.saturating_sub(15))).dim())
    }));
    out
}

#[cfg(test)]
mod tests {
    use super::{Item, Kind, Report, Slice, bar, report_lines};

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
            slices: vec![
                slice(Kind::System, 181, 0),
                slice(Kind::Trash, 39, 9),
                slice(Kind::Orphan, 21, 1),
                slice(Kind::Auto, 96, 31),
                slice(Kind::Fixed, 108, 19),
                slice(Kind::Other, 5, 2),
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
            trash_days: 15,
            dying: 0,
        }
    }

    fn plain(report: &Report, width: usize) -> Vec<String> {
        report_lines(report, width).iter().map(|l| console::strip_ansi_codes(l).into_owned()).collect()
    }

    #[test]
    fn every_line_fits_the_terminal() {
        for columns in [60, 80, 120] {
            for line in plain(&full_report(), columns - 3) {
                assert!(line.chars().count() <= columns, "{columns}: {line}");
            }
        }
    }

    #[test]
    fn held_space_sums_only_the_snapshots() {
        let text = plain(&full_report(), 77).join("\n");
        assert!(text.contains("preso em snapshots     269.0 GiB"), "{text}");
        assert!(text.contains("1 restore antigo") && text.contains("31 checkpoints"));
        assert!(text.contains("órfãos saem na hora; checkpoints, após 15 dias na lixeira"));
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
    fn without_snapshots_nothing_suggests_cleaning() {
        let report = Report {
            total: 100 * GIB,
            slices: vec![slice(Kind::System, 40, 0), slice(Kind::Trash, 0, 0), slice(Kind::Metadata, 2, 0)],
            items: Vec::new(),
            trash_days: 15,
            dying: 0,
        };
        let text = plain(&report, 77).join("\n");
        assert!(text.contains("nenhum espaço preso em snapshots"));
        assert!(!text.contains("lixeira") && !text.contains("Limpar") && !text.contains("Maiores"));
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
