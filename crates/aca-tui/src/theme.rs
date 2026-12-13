//! The interface's colors, like kitty themes: named sets, with latte (light, the default) and mocha (dark) built in; your own
//! go in ~/.config/aca/themes/<NAME>.toml. Switch with `aca theme use <NAME>` (or 「主题」 (theme) on the `^S` settings page:
//! ↑↓ previews live on the whole screen, `open_themes` in ui.rs); which one is used is kept in config.toml:
//!
//! ```toml
//! [theme]
//! name = "latte"
//! ```
//!
//! The ACA_THEME=<NAME> environment variable overrides it (dark / light are aliases for mocha / latte. A phone connecting over
//! mosh can't query the terminal background, so dark vs light can't be told automatically).
//!
//! A theme file writes only what differs from base; the color names are the ones `aca theme` lists (`aca theme new <NAME>`
//! generates one with everything commented out):
//!
//! ```toml
//! base = "latte"      # which theme to start from, omitted = latte. A file named like a built-in replaces it,
//!                     # and base = "latte" in it means the built-in
//! dark = false        # whether it's a dark theme (listed separately), omitted = as base
//! accent = "#1E66F5"
//! series = ["#5992E7", "#F09362", "#51BFBB", "#C66CA1", "#71B262", "#DF8E1D"]   # one more = one more account gets a color
//! ```
//!
//! Colors are "#RRGGBB", terminal color names (red, lightblue, darkgray…, following the terminal's palette), color numbers
//! 0~255, or "reset" (the terminal's default text color).
//! A running aca switches within a second of saving; a wrong name or color counts as not written (one bad entry in series /
//! parts and the whole list counts as not written), and `aca theme` lists them.
//! Body text isn't handled here; it's the terminal's own. The screen has two grounds: the terminal's own background (the
//! column beside the list, the row the cursor is on) and `back`, laid under everything else; `back = "reset"` leaves
//! the whole screen on the terminal's background.
//!
//! The two built-ins: the terminal's 16 colors have nothing like a "pale purple background", so RGB is hard-coded; state,
//! minor text, hints and accounts are hard-coded too: the terminal's own yellow and green have contrast of only 2~3 on a light
//! background, DIM (kitty fades by 0.4 by default) only 1.9, so whole areas of minor text are a strain to read.
//! All of latte's text has contrast ≥ 4.3 (separators aside).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use aca_core::i18n::Tr;
use aca_core::{t, tr};

/// What each one is and where it's used: see `tokens()` (the names written in theme files are the field names)
#[derive(Clone, Copy)]
pub struct Pal {
    pub accent: Color,
    pub on_accent: Color,
    pub sel: Color,
    pub pick: Color,
    pub back: Color,
    pub fade: Color,
    pub shadow: Color,
    pub minor: Color,
    pub faint: Color,
    pub rule: Color,
    pub warn: Color,
    pub hint: Color,
    pub hint_typed: Color,
    pub on_hint: Color,
    pub red: Color,
    pub green: Color,
    pub amber: Color,
    pub muted: Color,
    pub hunk: Color,
    pub claude: Color,
    pub codex: Color,
    pub pi: Color,
    pub omp: Color,
    pub opencode: Color,
    pub agy: Color,
    pub total: Color,
    pub other: Color,
    pub track: Color,
    /// Account colors in the billing panel, one slot per account (slots are kept in aca-records' slots.rs and follow the account, not its
    /// rank); as many slots as colors.
    /// The defaults are Catppuccin's blue / peach / teal / pink / green hues, avoiding state red and yellow and accent purple
    /// (purple belongs to the bars not split by account).
    /// The originals are meant for text and too loud as bars; with chroma pushed too low and lightness in the middle, warm
    /// colors turn muddy (brick red, grayish purple). So chroma stays around 0.13
    /// (teal can't reach it, 0.10), and warm colors go lighter: lightness 0.65~0.75 in the light theme, 0.53~0.65 in the dark.
    /// The order and each one's lightness were picked by running a palette check (light background #EFF1F5, dark background
    /// #1E1E2E): neighbors are told apart under color-blindness simulation and normal vision
    /// (pink and teal clash in hue and are separated by lightness, so pink is the darkest), the first three all pairwise;
    /// a sixth (lavender / sky / flamingo …) always clashes with one before it, so there are only five by default, and extra
    /// accounts are drawn in other's gray
    pub series: &'static [Color],
    /// The five segments of the where-the-money-went bar: the accent hue from light to dark (dark to light in a dark theme),
    /// not competing with account or state colors; even the lightest segment has 2:1 contrast against the background
    pub parts: [Color; 5],
    /// The four levels of weekday × hour, darker for more spent
    pub heat: [Color; 4],
    /// Code highlighting (see `hl`): keywords, strings, numbers and constants, functions, types, comments
    pub syn_kw: Color,
    pub syn_str: Color,
    pub syn_num: Color,
    pub syn_fn: Color,
    pub syn_ty: Color,
    pub syn_com: Color,
    /// Background of added / removed lines in changes
    pub add_bg: Color,
    pub del_bg: Color,
}

/// (category, name, where it's used, the field). `aca theme` lists them in this order; changing a color looks it up by name
fn tokens(p: &mut Pal) -> [(&'static str, &'static str, &'static str, &mut Color); 36] {
    [
        (
            t!("界面", "Interface"),
            "accent",
            t!(
                "强调色:顶栏标签、预览边框、底栏主操作、弹窗边框",
                "accent: the tabs on top, the preview frame, the main action in the bottom bar, popup borders"
            ),
            &mut p.accent,
        ),
        (t!("界面", "Interface"), "on_accent", t!("强调色背景上的文字", "text on the accent color"), &mut p.on_accent),
        (t!("界面", "Interface"), "sel", t!("选中项的背景色", "background of the selected item"), &mut p.sel),
        (t!("界面", "Interface"), "pick", t!("多选(v)选中行的背景色", "background of the rows selected with v"), &mut p.pick),
        (
            t!("界面", "Interface"),
            "back",
            t!(
                "左栏、列表、顶栏、底栏的背景色(reset = 不铺)",
                "background of the rail, the list, the top and bottom bars (reset = none)"
            ),
            &mut p.back,
        ),
        (t!("界面", "Interface"), "fade", t!("弹窗打开时底层的文字", "text of the layer under an open popup"), &mut p.fade),
        (t!("界面", "Interface"), "shadow", t!("弹窗的阴影(不再使用)", "popup shadow (no longer drawn)"), &mut p.shadow),
        (
            t!("界面", "Interface"),
            "minor",
            t!("次要文字:编号、时间、目录、计数、按键说明", "minor text: numbers, times, directories, counts, key hints"),
            &mut p.minor,
        ),
        (
            t!("界面", "Interface"),
            "faint",
            t!("分隔符号:• │ ▾ └ 和小标题后的线", "separator symbols: • │ ▾ └, the line after a subheading"),
            &mut p.faint,
        ),
        (
            t!("界面", "Interface"),
            "rule",
            t!("栏间的竖线和整条的横线", "the line between columns and the rules across one"),
            &mut p.rule,
        ),
        (
            t!("界面", "Interface"),
            "warn",
            t!("提示和警告文字、便签和置顶标记", "hint / warning text, the marks for drafts and pins"),
            &mut p.warn,
        ),
        (
            t!("界面", "Interface"),
            "hint",
            t!("空格跳转时待按字母的背景色", "background of the letters still to type when jumping with space"),
            &mut p.hint,
        ),
        (
            t!("界面", "Interface"),
            "hint_typed",
            t!("空格跳转时已按字母的背景色", "background of the letters already typed when jumping"),
            &mut p.hint_typed,
        ),
        (t!("界面", "Interface"), "on_hint", t!("跳转字母", "the jump letters themselves"), &mut p.on_hint),
        (
            t!("状态", "State"),
            "red",
            t!(
                "◆ 等待回应 / ✕ 出错;删除确认框、改动页删除的行、额度 ≥ 90%",
                "◆ needs you / ✕ error; delete confirmations, removed lines in diffs, quota ≥ 90%"
            ),
            &mut p.red,
        ),
        (
            t!("状态", "State"),
            "green",
            t!("● 运行中;改动页新增的行;多选(v)选中标记", "● running; added lines in diffs; the mark on rows selected with v"),
            &mut p.green,
        ),
        (t!("状态", "State"), "amber", t!("◐ 未读;额度 ≥ 70%", "◐ finished, unread; quota ≥ 70%"), &mut p.amber),
        (t!("状态", "State"), "muted", t!("○ 空闲 / ■ 已停止", "○ idle / ■ not running"), &mut p.muted),
        (t!("状态", "State"), "hunk", t!("改动页的 @@ 行、重命名的文件", "the @@ line in diffs, renamed files"), &mut p.hunk),
        (t!("账号", "Accounts"), "claude", t!("列表中 Claude 的账号名", "Claude account names in the list"), &mut p.claude),
        (t!("账号", "Accounts"), "codex", t!("列表中 Codex 的账号名", "Codex account names in the list"), &mut p.codex),
        (t!("账号", "Accounts"), "pi", t!("列表中 Pi 的账号名", "Pi account names in the list"), &mut p.pi),
        (t!("账号", "Accounts"), "omp", t!("列表中 omp 的账号名", "omp account names in the list"), &mut p.omp),
        (t!("账号", "Accounts"), "opencode", t!("列表中 OpenCode 的账号名", "OpenCode account names in the list"), &mut p.opencode),
        (t!("账号", "Accounts"), "agy", t!("列表中 Antigravity 的账号名", "Antigravity account names in the list"), &mut p.agy),
        (
            t!("计费", "Billing"),
            "total",
            t!(
                "不区分账号的条:趋势图、按模型、按目录、额度低于 70% 的条",
                "bars not split by account: trend sparkline, by model, by directory, quotas under 70%"
            ),
            &mut p.total,
        ),
        (t!("计费", "Billing"), "other", t!("无颜色的账号(「其他」)", "accounts without a color (“other”)"), &mut p.other),
        (t!("计费", "Billing"), "track", t!("额度条的剩余部分", "the unused part of a quota bar"), &mut p.track),
        (t!("代码", "Code"), "syn_kw", t!("会话记录(Z)中代码的关键字", "keywords in code in the session record (Z)"), &mut p.syn_kw),
        (t!("代码", "Code"), "syn_str", t!("代码中的字符串", "strings in code"), &mut p.syn_str),
        (t!("代码", "Code"), "syn_num", t!("代码中的数字、常量", "numbers and constants in code"), &mut p.syn_num),
        (t!("代码", "Code"), "syn_fn", t!("代码中的函数名", "function names in code"), &mut p.syn_fn),
        (t!("代码", "Code"), "syn_ty", t!("代码中的类型名", "type names in code"), &mut p.syn_ty),
        (t!("代码", "Code"), "syn_com", t!("代码中的注释", "comments in code"), &mut p.syn_com),
        (
            t!("代码", "Code"),
            "add_bg",
            t!("会话记录改动中新增行的背景色", "background of added lines in the session record's changes"),
            &mut p.add_bg,
        ),
        (
            t!("代码", "Code"),
            "del_bg",
            t!("会话记录改动中删除行的背景色", "background of removed lines in the session record's changes"),
            &mut p.del_bg,
        ),
    ]
}

/// The five segments of the where-the-money-went bar; parts is written in this order
const PARTS: [Tr; 5] = [
    Tr::new("输入", "input"),
    Tr::new("缓存写", "cache write"),
    Tr::new("缓存读", "cache read"),
    Tr::new("输出", "output"),
    Tr::new("搜索", "search"),
];
/// The four levels of weekday × hour; heat is written in this order
const HEAT: [Tr; 4] = [Tr::new("最少", "least"), Tr::new("少", "less"), Tr::new("多", "more"), Tr::new("最多", "most")];

const LIGHT: Pal = Pal {
    accent: Color::Rgb(0x88, 0x39, 0xEF),
    on_accent: Color::Rgb(0xFF, 0xFF, 0xFF),
    sel: Color::Rgb(0xE2, 0xD8, 0xF6),
    pick: Color::Rgb(0xD4, 0xEC, 0xD0),
    back: Color::Rgb(0xE6, 0xE9, 0xEF),
    fade: Color::Rgb(0xBC, 0xC0, 0xCC),
    shadow: Color::Rgb(0xC9, 0xCD, 0xD8),
    minor: Color::Rgb(0x6C, 0x6F, 0x85),
    faint: Color::Rgb(0x8C, 0x8F, 0xA1),
    rule: Color::Rgb(0xBC, 0xC0, 0xCC),
    warn: Color::Rgb(0x9A, 0x5B, 0x00),
    hint: Color::Yellow,
    hint_typed: Color::DarkGray,
    on_hint: Color::Black,
    red: Color::Rgb(0xD2, 0x0F, 0x39),
    green: Color::Rgb(0x2E, 0x7D, 0x32),
    amber: Color::Rgb(0xB0, 0x6A, 0x00),
    muted: Color::Rgb(0x6C, 0x6F, 0x85),
    hunk: Color::Cyan,
    claude: Color::Rgb(0xC2, 0x41, 0x0C),
    codex: Color::Rgb(0x25, 0x63, 0xEB),
    pi: Color::Rgb(0x0F, 0x76, 0x6E),
    omp: Color::Rgb(0x7C, 0x3A, 0xED),
    opencode: Color::Rgb(0xBE, 0x18, 0x5D),
    agy: Color::Rgb(0x0E, 0x74, 0x90),
    series: &[
        Color::Rgb(0x59, 0x92, 0xE7),
        Color::Rgb(0xF0, 0x93, 0x62),
        Color::Rgb(0x51, 0xBF, 0xBB),
        Color::Rgb(0xC6, 0x6C, 0xA1),
        Color::Rgb(0x71, 0xB2, 0x62),
    ],
    total: Color::Rgb(0xB2, 0x9C, 0xE8),
    other: Color::Rgb(0xAC, 0xB0, 0xBE),
    track: Color::Rgb(0xDC, 0xDF, 0xE8),
    parts: [
        Color::Rgb(0xB6, 0x9E, 0xEE),
        Color::Rgb(0xA1, 0x80, 0xE7),
        Color::Rgb(0x8E, 0x61, 0xDF),
        Color::Rgb(0x7C, 0x42, 0xD3),
        Color::Rgb(0x66, 0x2C, 0xB5),
    ],
    heat: [Color::Rgb(0xD2, 0xC5, 0xF7), Color::Rgb(0xB9, 0xA0, 0xF4), Color::Rgb(0xA2, 0x7A, 0xEF), Color::Rgb(0x8C, 0x50, 0xE9)],
    syn_kw: Color::Rgb(0x88, 0x39, 0xEF),
    syn_str: Color::Rgb(0x2E, 0x7D, 0x32),
    syn_num: Color::Rgb(0xC2, 0x41, 0x0C),
    syn_fn: Color::Rgb(0x1D, 0x5F, 0xD9),
    syn_ty: Color::Rgb(0x12, 0x78, 0x80),
    syn_com: Color::Rgb(0x6C, 0x6F, 0x85),
    add_bg: Color::Rgb(0xDD, 0xEF, 0xDB),
    del_bg: Color::Rgb(0xF7, 0xDE, 0xE2),
};

const DARK: Pal = Pal {
    accent: Color::Rgb(0xCB, 0xA6, 0xF7),
    on_accent: Color::Rgb(0x1E, 0x1E, 0x2E),
    sel: Color::Rgb(0x3B, 0x34, 0x52),
    pick: Color::Rgb(0x2B, 0x45, 0x32),
    back: Color::Rgb(0x18, 0x18, 0x25),
    fade: Color::Rgb(0x58, 0x5B, 0x70),
    shadow: Color::Rgb(0x11, 0x11, 0x1B),
    minor: Color::Rgb(0xA6, 0xAD, 0xC8),
    faint: Color::Rgb(0x7F, 0x84, 0x9C),
    rule: Color::Rgb(0x45, 0x47, 0x5A),
    warn: Color::Rgb(0xF9, 0xE2, 0xAF),
    hint: Color::Yellow,
    hint_typed: Color::DarkGray,
    on_hint: Color::Black,
    red: Color::Rgb(0xF3, 0x8B, 0xA8),
    green: Color::Rgb(0xA6, 0xE3, 0xA1),
    amber: Color::Rgb(0xF9, 0xE2, 0xAF),
    muted: Color::Rgb(0xA6, 0xAD, 0xC8),
    hunk: Color::Cyan,
    claude: Color::Rgb(0xFA, 0xB3, 0x87),
    codex: Color::Rgb(0x89, 0xB4, 0xFA),
    pi: Color::Rgb(0x94, 0xE2, 0xD5),
    omp: Color::Rgb(0xCB, 0xA6, 0xF7),
    opencode: Color::Rgb(0xF4, 0x72, 0xB6),
    agy: Color::Rgb(0x67, 0xE8, 0xF9),
    series: &[
        Color::Rgb(0x58, 0x8C, 0xDA),
        Color::Rgb(0xCA, 0x77, 0x4A),
        Color::Rgb(0x21, 0x9B, 0xA1),
        Color::Rgb(0x9B, 0x4C, 0x7C),
        Color::Rgb(0x60, 0x9B, 0x53),
    ],
    total: Color::Rgb(0x92, 0x74, 0xC3),
    other: Color::Rgb(0x6C, 0x70, 0x86),
    track: Color::Rgb(0x31, 0x32, 0x44),
    parts: [
        Color::Rgb(0x60, 0x4B, 0x83),
        Color::Rgb(0x79, 0x5E, 0xA5),
        Color::Rgb(0x93, 0x72, 0xC8),
        Color::Rgb(0xB1, 0x8D, 0xE5),
        Color::Rgb(0xD1, 0xAF, 0xFA),
    ],
    heat: [Color::Rgb(0x48, 0x39, 0x62), Color::Rgb(0x6D, 0x53, 0x98), Color::Rgb(0x9B, 0x77, 0xCD), Color::Rgb(0xCB, 0xA6, 0xF7)],
    syn_kw: Color::Rgb(0xCB, 0xA6, 0xF7),
    syn_str: Color::Rgb(0xA6, 0xE3, 0xA1),
    syn_num: Color::Rgb(0xFA, 0xB3, 0x87),
    syn_fn: Color::Rgb(0x89, 0xB4, 0xFA),
    syn_ty: Color::Rgb(0x94, 0xE2, 0xD5),
    syn_com: Color::Rgb(0x93, 0x99, 0xB2),
    add_bg: Color::Rgb(0x2A, 0x3D, 0x33),
    del_bg: Color::Rgb(0x45, 0x29, 0x3A),
};

/// Built-in themes: (name, dark?, colors)
const BUILTIN: [(&str, bool, &Pal); 2] = [("latte", false, &LIGHT), ("mocha", true, &DARK)];

/// One theme
#[derive(Clone)]
pub struct Theme {
    pub name: String,
    pub dark: bool,
    pub pal: Pal,
    /// The theme file; None for built-ins
    pub file: Option<PathBuf>,
    /// The base theme (`aca theme` marks what's changed); None for built-ins
    parent: Option<(String, Pal)>,
}

fn builtin(name: &str) -> Option<Theme> {
    BUILTIN.iter().find(|b| b.0 == name).map(|b| Theme { name: name.to_string(), dark: b.1, pal: *b.2, file: None, parent: None })
}

fn latte() -> Theme {
    builtin("latte").expect("内置")
}

/// Where theme files live: themes/ next to config.toml (follows ACA_CONFIG in tests)
fn themes_dir() -> PathBuf {
    crate::config::path().parent().map_or_else(|| PathBuf::from("themes"), |d| d.join("themes"))
}

/// Whether the name works as a file name
fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\'])
}

/// Look up by name: a file in themes/ first (except while that file itself is being parsed, e.g. base = "latte" in latte.toml),
/// then the built-ins.
/// seen: files already being parsed in this chain of bases; looping back counts as missing
fn resolve(name: &str, dir: &Path, seen: &mut Vec<String>, bad: &mut Vec<String>) -> Option<Theme> {
    let file = dir.join(format!("{name}.toml"));
    if !valid_name(name) || seen.iter().any(|s| s == name) || !file.is_file() {
        return builtin(name);
    }
    seen.push(name.to_string());
    let at = format!("themes/{name}.toml");
    let t = match std::fs::read_to_string(&file)
        .map_err(|e| e.to_string())
        .and_then(|s| s.parse::<toml::Table>().map_err(|e| e.message().trim().to_string()))
    {
        Ok(t) => t,
        Err(e) => {
            bad.push(tr!("无法读取 {at},已忽略:{e}", "{at} can't be read, treated as missing: {e}"));
            return builtin(name);
        }
    };
    let base = match t.get("base") {
        None => "latte".to_string(),
        Some(toml::Value::String(s)) => s.trim().to_string(),
        Some(v) => {
            bad.push(tr!("{at} base = {v}:应为主题名,已改用 latte", "{at} base = {v}: should be a theme name; starting from latte"));
            "latte".to_string()
        }
    };
    let parent = resolve(&base, dir, seen, bad).unwrap_or_else(|| {
        bad.push(tr!("{at} base = \"{base}\":主题不存在,已改用 latte", "{at} base = \"{base}\": no such theme; starting from latte"));
        latte()
    });
    let dark = match t.get("dark") {
        None => parent.dark,
        Some(toml::Value::Boolean(b)) => *b,
        Some(v) => {
            bad.push(tr!("{at} dark = {v}:应为 true 或 false", "{at} dark = {v}: write true or false"));
            parent.dark
        }
    };
    let pal = apply(parent.pal, &t, &at, bad);
    Some(Theme { name: name.to_string(), dark, pal, file: Some(file), parent: Some((parent.name, parent.pal)) })
}

fn color(v: &toml::Value) -> Option<Color> {
    v.as_str()?.trim().parse().ok()
}

/// Change base's colors. series is replaced whole (as many slots as written), parts is changed from the start (the first few will do)
fn apply(mut p: Pal, over: &toml::Table, at: &str, bad: &mut Vec<String>) -> Pal {
    for (k, v) in over {
        let list = |v: &toml::Value, max: usize, bad: &mut Vec<String>| {
            let Some(a) = v.as_array().filter(|a| !a.is_empty() && a.len() <= max) else {
                bad.push(tr!(
                    "{at} {k}:应写成 [\"#RRGGBB\", …]{}",
                    "{at} {k}: write it as [\"#RRGGBB\", …]{}",
                    if max < usize::MAX { tr!(",最多 {max} 个", ", at most {max}") } else { String::new() }
                ));
                return None;
            };
            let got: Vec<Color> = a.iter().filter_map(color).collect();
            if got.len() < a.len() {
                bad.push(tr!("{at} {k}:包含无法识别的颜色,已忽略整组", "{at} {k}: has a color it can't read; the whole list is ignored"));
                return None;
            }
            Some(got)
        };
        match k.as_str() {
            "base" | "dark" => {}
            "series" => {
                if let Some(c) = list(v, usize::MAX, bad) {
                    // Each theme read leaks a little memory: only on startup, when a theme file changes, and when the theme list opens
                    p.series = c.leak();
                }
            }
            "parts" => {
                if let Some(c) = list(v, PARTS.len(), bad) {
                    p.parts[..c.len()].copy_from_slice(&c);
                }
            }
            "heat" => {
                if let Some(c) = list(v, HEAT.len(), bad) {
                    p.heat[..c.len()].copy_from_slice(&c);
                }
            }
            _ => match tokens(&mut p).into_iter().find(|x| x.1 == k) {
                Some((.., slot)) => match color(v) {
                    Some(c) => *slot = c,
                    None => bad.push(tr!("{at} {k} = {v}:无法识别的颜色", "{at} {k} = {v}: unknown color")),
                },
                None => bad.push(tr!("{at} {k}:名称不存在(运行 aca theme 查看)", "{at} {k}: no such name (aca theme lists them)")),
            },
        }
    }
    p
}

/// [theme] name in config.toml
fn configured(text: &str, bad: &mut Vec<String>) -> Option<String> {
    let t = match text.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => {
            if !text.trim().is_empty() {
                bad.push(tr!("config.toml 格式有误,已全部忽略:{}", "config.toml is malformed, all of it ignored: {}", e.message().trim()));
            }
            return None;
        }
    };
    let th = t.get("theme")?.as_table()?;
    let mut name = None;
    for (k, v) in th {
        match (k.as_str(), v) {
            ("name", toml::Value::String(s)) => name = Some(s.trim().to_string()),
            _ => bad.push(tr!("config.toml [theme] {k}:只支持 name = \"主题名\"", "config.toml [theme] {k}: only name = \"<theme>\"")),
        }
    }
    name
}

/// ACA_THEME's dark / light
fn alias(v: &str) -> String {
    match v.trim().to_ascii_lowercase().as_str() {
        "dark" => "mocha".into(),
        "light" => "latte".into(),
        _ => v.trim().to_string(),
    }
}

/// Which one to use: picked in the interface (only in a terminal with ACA_THEME set) > ACA_THEME > config.toml > latte
fn pick(cfg: &str, dir: &Path, env: Option<&str>, chosen: Option<&str>) -> (Theme, Vec<String>) {
    let mut bad = vec![];
    let from_cfg = configured(cfg, &mut bad);
    let name = chosen
        .map(str::to_string)
        .or_else(|| env.filter(|v| !v.trim().is_empty()).map(alias))
        .or(from_cfg)
        .unwrap_or_else(|| "latte".into());
    let t = resolve(&name, dir, &mut vec![], &mut bad).unwrap_or_else(|| {
        bad.push(tr!("主题 {name} 不存在,已改用 latte", "no theme named {name}; using latte"));
        latte()
    });
    (t, bad)
}

/// All themes: light first, then dark; within each, built-ins first, then by name
fn all_in(dir: &Path, bad: &mut Vec<String>) -> Vec<Theme> {
    let mut names: Vec<String> = BUILTIN.iter().map(|b| b.0.to_string()).collect();
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".toml").map(str::to_string))
        .filter(|n| valid_name(n) && !names.contains(n))
        .collect();
    files.sort();
    names.extend(files);
    let mut v: Vec<Theme> = names.iter().filter_map(|n| resolve(n, dir, &mut vec![], bad)).collect();
    v.sort_by_key(|t| t.dark);
    v
}

static PAL: RwLock<Option<&'static Pal>> = RwLock::new(None);
/// Picked in the interface in a terminal with ACA_THEME set: this aca uses it (otherwise, once saved to config.toml, the next
/// reload is overridden by ACA_THEME again)
static CHOSEN: Mutex<Option<String>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Each test runs on its own thread: the theme list's preview only changes what this thread sees
    static TEST_PAL: std::cell::Cell<Option<&'static Pal>> = const { std::cell::Cell::new(None) };
}

fn env() -> Option<String> {
    std::env::var("ACA_THEME").ok().filter(|v| !v.trim().is_empty())
}

/// The theme to use now (tests only use the built-in latte, never this machine's config)
fn load() -> (Theme, Vec<String>) {
    if cfg!(test) {
        return (latte(), vec![]);
    }
    let text = std::fs::read_to_string(crate::config::path()).unwrap_or_default();
    let chosen = CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    pick(&text, &themes_dir(), env().as_deref(), chosen.as_deref())
}

pub fn pal() -> &'static Pal {
    #[cfg(test)]
    if let Some(p) = TEST_PAL.get() {
        return p;
    }
    if let Some(p) = *PAL.read().unwrap_or_else(|e| e.into_inner()) {
        return p;
    }
    let p: &'static Pal = Box::leak(Box::new(load().0.pal));
    *PAL.write().unwrap_or_else(|e| e.into_inner()) = Some(p);
    p
}

/// Switch the whole interface to this one (the theme list's preview)
pub fn set(p: &'static Pal) {
    #[cfg(test)]
    {
        TEST_PAL.set(Some(p));
        return;
    }
    #[allow(unreachable_code)]
    {
        *PAL.write().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }
}

/// In tests, see how a theme file draws (bill's show)
#[cfg(test)]
pub fn from_dir(name: &str, dir: &Path) -> Option<Pal> {
    resolve(name, dir, &mut vec![], &mut vec![]).map(|t| t.pal)
}

/// The name of the theme in use
pub fn current() -> String {
    load().0.name
}

/// What the theme list lists: all themes
pub fn list() -> Vec<Theme> {
    if cfg!(test) {
        return BUILTIN.iter().filter_map(|b| builtin(b.0)).collect();
    }
    all_in(&themes_dir(), &mut vec![])
}

/// Use this one: written to [theme] name in config.toml (other content and comments kept as is). Err is a line for the bottom bar
pub fn choose(name: &str) -> Result<(), String> {
    if cfg!(test) {
        return Ok(());
    }
    if env().is_some() {
        *CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.to_string());
    }
    crate::config::set("theme", "name", toml::Value::String(name.to_string()))
}

/// Set [theme] name to name (see `config::with_value`)
#[cfg(test)]
fn with_name(text: &str, name: &str) -> Option<String> {
    crate::config::with_value(text, "theme", "name", &toml::Value::String(name.to_string()))
}

/// ACA_THEME is set: the settings page marks it after the name (this terminal follows it)
pub fn forced() -> bool {
    env().is_some()
}

/// Mistakes in config.toml's [theme] and in the files in themes/ (treated as not written), listed on the settings page
pub fn problems() -> Vec<String> {
    if cfg!(test) {
        return vec![];
    }
    let mut bad = load().1;
    all_in(&themes_dir(), &mut bad);
    bad.dedup();
    bad
}

/// Mtime and size of config.toml and of each file in themes/, to tell whether they changed
fn stamp() -> Vec<(PathBuf, Option<(SystemTime, u64)>)> {
    let one = |p: PathBuf| {
        let m = std::fs::metadata(&p).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        (p, m)
    };
    let mut v = vec![one(crate::config::path())];
    let mut files: Vec<PathBuf> = std::fs::read_dir(themes_dir()).into_iter().flatten().flatten().map(|e| e.path()).collect();
    files.sort();
    v.extend(files.into_iter().map(one));
    v
}

/// Called by the main loop every frame: at most once a second, checks whether config.toml or themes/ changed and if so reloads
/// (the next frame uses the new colors everywhere).
/// Returns true on a change: the other settings in config.toml (input method) are reloaded too
pub fn refresh() -> bool {
    type Seen = Option<(Instant, Vec<(PathBuf, Option<(SystemTime, u64)>)>)>;
    static SEEN: Mutex<Seen> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.as_ref().is_some_and(|s| s.0.elapsed() < Duration::from_secs(1)) {
        return false;
    }
    let now = stamp();
    let changed = seen.as_ref().is_some_and(|s| s.1 != now);
    *seen = Some((Instant::now(), now));
    if changed {
        set(Box::leak(Box::new(load().0.pal)));
    }
    changed
}

/// Minor text
pub fn minor() -> Style {
    Style::new().fg(pal().minor)
}

/// Separators
pub fn faint() -> Style {
    Style::new().fg(pal().faint)
}

/// The line between columns and the rules across one: fainter than the separators, a line only has to part two things
pub fn rule() -> Style {
    Style::new().fg(pal().rule)
}

/// The ground the rail, the list and the bars lie on. What stands out from it (the column beside the list, the row the
/// cursor is on) is on the terminal's own background
pub fn ground() -> Style {
    Style::new().bg(pal().back)
}

/// What stands out from the ground: the terminal's own background
pub fn raised() -> Style {
    Style::new().bg(Color::Reset)
}

/// Hint / warning
pub fn warn() -> Style {
    Style::new().fg(pal().warn)
}

pub fn accent() -> Style {
    Style::new().fg(pal().accent)
}

/// Small label / current button on the accent color
pub fn chip() -> Style {
    Style::new().fg(pal().on_accent).bg(pal().accent).add_modifier(Modifier::BOLD)
}

// ---------- aca theme ----------

/// Swatch: terminal color names use the terminal's ANSI background, following the terminal's palette
fn swatch(c: Color) -> String {
    let bg = match c {
        Color::Reset => return "      ".into(),
        Color::Rgb(r, g, b) => format!("48;2;{r};{g};{b}"),
        Color::Indexed(n) => format!("48;5;{n}"),
        Color::Black => "40".into(),
        Color::Red => "41".into(),
        Color::Green => "42".into(),
        Color::Yellow => "43".into(),
        Color::Blue => "44".into(),
        Color::Magenta => "45".into(),
        Color::Cyan => "46".into(),
        Color::Gray => "47".into(),
        Color::DarkGray => "100".into(),
        Color::LightRed => "101".into(),
        Color::LightGreen => "102".into(),
        Color::LightYellow => "103".into(),
        Color::LightBlue => "104".into(),
        Color::LightMagenta => "105".into(),
        Color::LightCyan => "106".into(),
        Color::White => "107".into(),
    };
    format!("\x1b[{bg}m      \x1b[0m")
}

/// One row: swatch, name, value (marked * when it differs from base, followed by what it is in base), where it's used
fn row(color: bool, name: &str, c: Color, was: Option<(&str, Color)>, about: &str) -> String {
    let changed = was.filter(|w| w.1 != c);
    let val = if changed.is_some() { format!("{c} *") } else { c.to_string() };
    let tail = changed.map_or(String::new(), |(b, w)| tr!("({b} 中的 {w})", "({w} in {b})"));
    let sw = if color { swatch(c) } else { String::new() };
    format!("  {sw} {name:<12} {val:<10} {about}{tail}")
}

/// Write the home directory in a path as ~
fn tilde(p: &Path) -> String {
    let s = p.display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    match s.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => s,
    }
}

fn kind(t: &Theme) -> String {
    let dk = if t.dark { t!("深色", "dark") } else { t!("浅色", "light") };
    match &t.file {
        Some(f) => format!("{dk} · {}", tilde(f)),
        None => tr!("{dk} · 内置", "{dk} · built-in"),
    }
}

/// Every color of one theme
fn show(t: &Theme, now: &str, color: bool) {
    let using = if t.name == now { t!(" · 当前使用", " · in use") } else { "" };
    println!("{}", tr!("aca 的配色:{}({}{using})", "aca colors: {} ({}{using})", t.name, kind(t)));
    match &t.file {
        Some(f) => println!(
            "{}",
            tr!(
                "修改 {}:只写与 base 不同的项;保存后,运行中的 aca 会在一秒内更新",
                "edit {}, writing only what differs from base; open aca windows switch within a second of saving",
                tilde(f)
            )
        ),
        None => println!(
            "{}",
            tr!(
                "内置主题不能修改:用 aca theme new 我的 {} 复制一份再改,然后 aca theme use 我的",
                "built-ins can't be edited: aca theme new mine {} makes a copy to edit, then aca theme use mine",
                t.name
            )
        ),
    }
    let mut p = t.pal;
    let mut base = t.parent.as_ref().map(|x| x.1).unwrap_or(p);
    let bname = t.parent.as_ref().map_or("", |x| x.0.as_str());
    let olds: Vec<Color> = tokens(&mut base).into_iter().map(|x| *x.3).collect();
    let mut last = "";
    for ((group, name, about, c), old) in tokens(&mut p).into_iter().zip(olds) {
        if group != last {
            println!("\n{group}");
            last = group;
        }
        println!("{}", row(color, name, *c, t.parent.as_ref().map(|_| (bname, old)), about));
    }
    // Who each slot belongs to now (as kept by aca-records' slots.rs)
    let owners = aca_records::paths::state_file("colors").and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
    let owner = |i: usize| owners.lines().filter_map(|l| l.split_once('\t')).find(|x| x.0 == i.to_string()).map(|x| x.1.to_string());
    let changed = t.parent.is_some() && p.series != base.series;
    println!(
        "{}",
        tr!(
            "\n计费 · 账号颜色 series{}:每个账号占一个位置,首次出现时分配、之后不变;位置数等于颜色数,超出的账号用 other 的灰色",
            "\nBilling · account colors series{}: one slot per account, given when first seen and then kept; as many slots as colors, extra accounts are drawn in other's gray",
            if changed { " *" } else { "" }
        )
    );
    for (i, &c) in p.series.iter().enumerate() {
        let who = owner(i).unwrap_or_else(|| t!("(未设置)", "(free)").into());
        println!("{}", row(color, &format!("series {}", i + 1), c, None, &who));
    }
    if changed {
        println!("{}", tr!("  {bname} 中:{}", "  in {bname}: {}", base.series.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")));
    }
    println!("{}", tr!("\n计费 · 费用构成条 parts", "\nBilling · the where-the-money-went bar, parts"));
    for (i, (&c, name)) in p.parts.iter().zip(PARTS).enumerate() {
        println!("{}", row(color, &format!("parts {}", i + 1), c, t.parent.as_ref().map(|_| (bname, base.parts[i])), &name));
    }
    println!("{}", tr!("\n计费 · 星期 × 钟点 heat", "\nBilling · weekday × hour, heat"));
    for (i, (&c, name)) in p.heat.iter().zip(HEAT).enumerate() {
        println!("{}", row(color, &format!("heat {}", i + 1), c, t.parent.as_ref().map(|_| (bname, base.heat[i])), &name));
    }
}

/// All themes, one per line: the one in use marked ✓, then a row of swatches (accent, state, account colors)
fn show_list(v: &[Theme], now: &str, color: bool) {
    println!(
        "{}",
        tr!(
            "\n可用主题(aca theme use 名字 切换,aca theme 名字 查看颜色):",
            "\nThemes (aca theme use NAME switches, aca theme NAME shows its colors):"
        )
    );
    let w = v.iter().map(|t| t.name.width()).max().unwrap_or(0);
    for t in v {
        let dot = if t.name == now { "✓" } else { " " };
        let chips = if color {
            let p = &t.pal;
            let block = |c: Color| swatch(c).replace("      ", "  ");
            let mut s = block(p.accent);
            s.push(' ');
            for c in [p.red, p.green, p.amber] {
                s.push_str(&block(c));
            }
            s.push(' ');
            for &c in p.series {
                s.push_str(&block(c));
            }
            s + "  "
        } else {
            String::new()
        };
        println!("  {dot} {}{} {chips}{}", t.name, " ".repeat(w - t.name.width()), kind(t));
    }
}

/// `aca theme`: the colors of the theme in use, and all themes; `aca theme <NAME>` shows that one;
/// `aca theme use <NAME>` switches to it; `aca theme new <NAME> [FROM]` generates a theme file
pub fn run(args: &[String], color: bool) -> i32 {
    let dir = themes_dir();
    let mut bad = vec![];
    let (cur, cfg_bad) = load();
    bad.extend(cfg_bad);
    let all = all_in(&dir, &mut bad);
    let find = |n: &str| all.iter().find(|t| t.name == n).cloned();
    let code = match args.first().map(String::as_str) {
        None => {
            show(&cur, &cur.name, color);
            show_list(&all, &cur.name, color);
            0
        }
        Some("use") => match args.get(1).map(|n| (n, find(n))) {
            Some((_, Some(t))) => match choose(&t.name) {
                Ok(()) => {
                    let over = env().map_or(String::new(), |e| {
                        tr!(
                            "(当前终端设置了 ACA_THEME={e},在此打开的 aca 仍以它为准)",
                            " (this terminal sets ACA_THEME={e}, so aca opened here still follows it)"
                        )
                    });
                    println!(
                        "{}",
                        tr!(
                            "已切换到 {}({});运行中的 aca 会在一秒内更新{over}",
                            "switched to {} ({}); open aca windows switch within a second{over}",
                            t.name,
                            kind(&t)
                        )
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            },
            Some((n, None)) => {
                eprintln!("{}", tr!("主题 {n} 不存在", "no theme named {n}"));
                show_list(&all, &cur.name, color);
                1
            }
            None => {
                eprintln!("{}", tr!("aca theme use <名字>", "aca theme use <NAME>"));
                show_list(&all, &cur.name, color);
                2
            }
        },
        Some("new") => {
            let Some(name) = args.get(1).filter(|n| valid_name(n)) else {
                eprintln!(
                    "{}",
                    tr!("aca theme new <名字> [基于哪个主题,默认当前主题]", "aca theme new <NAME> [FROM, default: the current one]")
                );
                return 2;
            };
            let from = args.get(2).cloned().unwrap_or_else(|| cur.name.clone());
            let Some(base) = find(&from) else {
                eprintln!("{}", tr!("主题 {from} 不存在", "no theme named {from}"));
                show_list(&all, &cur.name, color);
                return 1;
            };
            let path = dir.join(format!("{name}.toml"));
            if path.exists() {
                eprintln!("{}", tr!("{} 已存在,可直接修改", "{} already exists; edit it directly", tilde(&path)));
                return 1;
            }
            match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, template(name, &base))) {
                Ok(()) => {
                    println!(
                        "{}",
                        tr!(
                            "已写入 {}:去掉要改那行前面的 # 再修改;启用:aca theme use {name}",
                            "wrote {}: remove the # in front of a line to change it; use it: aca theme use {name}",
                            tilde(&path)
                        )
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{}", tr!("无法写入 {}:{e}", "can't write {}: {e}", tilde(&path)));
                    1
                }
            }
        }
        Some(n) => match find(n) {
            Some(t) => {
                show(&t, &cur.name, color);
                0
            }
            None => {
                eprintln!(
                    "{}",
                    tr!(
                        "主题 {n} 不存在(aca theme use / new 用于切换、新建主题)",
                        "no theme named {n} (aca theme use / new switch and create themes)"
                    )
                );
                show_list(&all, &cur.name, color);
                1
            }
        },
    };
    bad.dedup();
    if !bad.is_empty() {
        println!("{}", tr!("\n未生效(已忽略):", "\nNot used (ignored):"));
        for b in &bad {
            println!("  {b}");
        }
    }
    code
}

/// The file `aca theme new` generates: base points at that theme, one line per color, all commented out (values from base);
/// removing a # changes that one
fn template(name: &str, base: &Theme) -> String {
    let q = |c: Color| format!("\"{c}\"");
    let mut p = base.pal;
    let mut s = tr!(
        "# aca 主题「{name}」:只需写出与 base 不同的颜色。去掉要修改的那一行前面的 #,再改值;保存后,已打开的 aca 会在一秒内应用。\n\
         # 颜色可以写 \"#RRGGBB\"、终端颜色名(red、lightblue、darkgray…)、0~255 的色号,或 \"reset\"。\n\
         # 启用:aca theme use {name};查看每种颜色的当前值:aca theme {name}\n\n\
         base = {}\n# dark = {}\n",
        "# aca theme “{name}”: write only what differs from base — remove the # in front of a line to change it;\n\
         # open aca windows switch within a second of saving.\n\
         # Colors are \"#RRGGBB\", terminal color names (red, lightblue, darkgray…), color numbers 0~255, or \"reset\".\n\
         # Use it: aca theme use {name}; what each color is now: aca theme {name}\n\n\
         base = {}\n# dark = {}\n",
        toml::Value::String(base.name.clone()),
        base.dark
    );
    let mut last = "";
    for (group, key, about, c) in tokens(&mut p) {
        if group != last {
            s.push_str(&format!("\n# ---- {group} ----\n"));
            last = group;
        }
        s.push_str(&format!("# {key} = {}    # {about}\n", q(*c)));
    }
    let arr = |v: &[Color]| v.iter().map(|&c| q(c)).collect::<Vec<_>>().join(", ");
    let names = |v: &[Tr]| v.iter().map(|x| x.get()).collect::<Vec<_>>().join(t!("、", ", "));
    s.push_str(&tr!(
        "\n# 账号颜色,每个账号占一个位置;颜色有几个就有几个位置,超出的账号用 other 的灰色\n# series = [{}]\n\
         # 计费页「用量」中的费用构成条,各段依次为:{}\n# parts = [{}]\n\
         # 计费页「按星期和钟点」的色块,花费越多颜色越深,依次为:{}\n# heat = [{}]\n",
        "\n# Account colors, one slot per account; as many slots as colors, extra accounts are drawn in other's gray\n\
         # series = [{}]\n\
         # The where-the-money-went bar: {}\n# parts = [{}]\n\
         # Weekday × hour, darker means more spent: {}\n# heat = [{}]\n",
        arr(p.series),
        names(&PARTS),
        arr(&p.parts),
        names(&HEAT),
        arr(&p.heat)
    ));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aca-themes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (n, t) in files {
            std::fs::write(d.join(n), t).unwrap();
        }
        d
    }

    #[test]
    fn a_theme_file_changes_only_what_it_names_on_top_of_its_base() {
        let d = dir(
            "base",
            &[
                (
                    "blue.toml",
                    "accent = \"#112233\"\nhint = \"lightblue\"\nseries = [\"#010203\", \"red\", \"7\"]\nparts = [\"#AABBCC\"]\nheat = [\"#010101\", \"#020202\"]\nacent = \"#000000\"\nsel = \"nope\"\n",
                ),
                ("night.toml", "base = \"mocha\"\nseries = [\"#010203\", \"oops\"]\n"),
                ("deeper.toml", "base = \"night\"\ndark = false\n"),
            ],
        );
        let mut bad = vec![];
        let t = resolve("blue", &d, &mut vec![], &mut bad).unwrap();
        assert!(!t.dark);
        assert_eq!((t.pal.accent, t.pal.hint, t.pal.sel), (Color::Rgb(0x11, 0x22, 0x33), Color::LightBlue, LIGHT.sel));
        assert_eq!(t.pal.series, &[Color::Rgb(1, 2, 3), Color::Red, Color::Indexed(7)]);
        assert_eq!((t.pal.parts[0], &t.pal.parts[1..]), (Color::Rgb(0xAA, 0xBB, 0xCC), &LIGHT.parts[1..]));
        assert_eq!((&t.pal.heat[..2], &t.pal.heat[2..]), (&[Color::Rgb(1, 1, 1), Color::Rgb(2, 2, 2)][..], &LIGHT.heat[2..]));
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad.iter().any(|b| b.contains("acent")) && bad.iter().any(|b| b.contains("sel")));
        // base is followed up level by level; one bad entry in series drops the whole list; dark can be changed
        let mut bad = vec![];
        let t = resolve("deeper", &d, &mut vec![], &mut bad).unwrap();
        assert_eq!((t.dark, t.pal.accent, t.pal.series), (false, DARK.accent, DARK.series));
        assert_eq!(t.parent.as_ref().unwrap().0, "night");
        assert_eq!(bad.len(), 1, "{bad:?}");
        // List: light first, built-ins first
        let names: Vec<String> = all_in(&d, &mut vec![]).into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["latte", "blue", "deeper", "mocha", "night"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_file_can_shadow_a_builtin_and_loops_fall_back() {
        let d = dir(
            "loop",
            &[
                ("latte.toml", "base = \"latte\"\naccent = \"#123456\"\n"),
                ("a.toml", "base = \"b\"\n"),
                ("b.toml", "base = \"a\"\naccent = \"#654321\"\n"),
                ("broken.toml", "accent = \n"),
            ],
        );
        let mut bad = vec![];
        let t = resolve("latte", &d, &mut vec![], &mut bad).unwrap();
        assert_eq!((t.pal.accent, t.pal.sel), (Color::Rgb(0x12, 0x34, 0x56), LIGHT.sel));
        assert!(bad.is_empty(), "{bad:?}");
        // a → b → a loops back: treated as missing, starts from latte, and says so
        let t = resolve("a", &d, &mut vec![], &mut bad).unwrap();
        assert_eq!(t.pal.accent, Color::Rgb(0x65, 0x43, 0x21));
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert!(resolve("broken", &d, &mut vec![], &mut vec![]).is_none());
        assert!(resolve("../x", &d, &mut vec![], &mut vec![]).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn which_theme_config_env_and_a_pick_decide() {
        let d = dir("pick", &[]);
        let cfg = "[theme]\nname = \"mocha\"\n";
        assert_eq!(pick("", &d, None, None).0.name, "latte");
        assert_eq!(pick(cfg, &d, None, None).0.name, "mocha");
        assert_eq!(pick(cfg, &d, Some("light"), None).0.name, "latte");
        assert_eq!(pick("", &d, Some("DARK"), None).0.name, "mocha");
        assert_eq!(pick(cfg, &d, Some("dark"), Some("latte")).0.name, "latte");
        let (t, bad) = pick("[theme]\nname = \"gone\"\nmode = \"dark\"\n", &d, None, None);
        assert_eq!((t.name.as_str(), bad.len()), ("latte", 2), "{bad:?}");
        let (t, bad) = pick("[theme\nbroken", &d, None, None);
        assert_eq!((t.name.as_str(), bad.len()), ("latte", 1));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn choosing_rewrites_only_the_theme_name() {
        assert_eq!(with_name("", "mocha").unwrap(), "[theme]\nname = \"mocha\"\n");
        let cfg = "# 我的设置\n[new_group]\ndefault_path = \"~/code\"  # 注释\n";
        assert_eq!(with_name(cfg, "mocha").unwrap(), format!("{cfg}\n[theme]\nname = \"mocha\"\n"));
        let cfg = "[theme] # 配色\nname = \"latte\"  # 旧的\n\n[new_group]\ndefault_path = \"~/code\"\n";
        let out = with_name(cfg, "我的 \"蓝\"").unwrap();
        assert!(out.starts_with("[theme] # 配色\nname = ") && out.ends_with("\n\n[new_group]\ndefault_path = \"~/code\"\n"), "{out}");
        assert_eq!(out.parse::<toml::Table>().unwrap()["theme"]["name"].as_str(), Some("我的 \"蓝\""));
        let cfg = "[new_group]\ndefault_path = \"x\"\n[theme]\n[other]\nname = \"not this\"\n";
        let out = with_name(cfg, "mocha").unwrap();
        assert_eq!(out, "[new_group]\ndefault_path = \"x\"\n[theme]\nname = \"mocha\"\n[other]\nname = \"not this\"\n");
        assert!(with_name("[theme\nbroken", "mocha").is_none());
    }

    #[test]
    fn a_new_theme_file_is_its_base_until_you_uncomment_a_line() {
        let base = builtin("mocha").unwrap();
        let text = template("我的", &base);
        let d = dir("tpl", &[("mine.toml", &text)]);
        let mut bad = vec![];
        let t = resolve("mine", &d, &mut vec![], &mut bad).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert!(t.dark);
        let (mut a, mut b) = (t.pal, DARK);
        let (x, y): (Vec<Color>, Vec<Color>) =
            (tokens(&mut a).into_iter().map(|x| *x.3).collect(), tokens(&mut b).into_iter().map(|x| *x.3).collect());
        assert_eq!(x, y);
        // Every color is in there; removing the # gives a valid setting line
        let on = text
            .replace("# accent = ", "accent = ")
            .replace("# series = ", "series = ")
            .replace("# parts = ", "parts = ")
            .replace("# heat = ", "heat = ");
        std::fs::write(d.join("mine.toml"), on).unwrap();
        let t = resolve("mine", &d, &mut vec![], &mut bad).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!((t.pal.accent, t.pal.series, t.pal.parts, t.pal.heat), (DARK.accent, DARK.series, DARK.parts, DARK.heat));
        let mut p = DARK;
        for (_, k, ..) in tokens(&mut p) {
            assert!(text.contains(&format!("# {k} = ")), "{k}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn code_colors_are_tokens_a_theme_file_can_change() {
        let d = dir("code", &[("c.toml", "syn_kw = \"blue\"\nadd_bg = \"#010203\"\n")]);
        let mut bad = vec![];
        let t = resolve("c", &d, &mut vec![], &mut bad).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!((t.pal.syn_kw, t.pal.add_bg, t.pal.syn_str), (Color::Blue, Color::Rgb(1, 2, 3), LIGHT.syn_str));
        let mut p = LIGHT;
        let code: Vec<&str> = tokens(&mut p).iter().filter(|x| x.0 == "代码").map(|x| x.1).collect();
        assert_eq!(code, ["syn_kw", "syn_str", "syn_num", "syn_fn", "syn_ty", "syn_com", "add_bg", "del_bg"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_ground_and_the_rules_are_tokens_and_reset_leaves_the_ground_off() {
        let d = dir("back", &[("flat.toml", "back = \"reset\"\nrule = \"#010203\"\n"), ("dim.toml", "base = \"mocha\"\n")]);
        let mut bad = vec![];
        let t = resolve("flat", &d, &mut vec![], &mut bad).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!((t.pal.back, t.pal.rule, t.pal.faint), (Color::Reset, Color::Rgb(1, 2, 3), LIGHT.faint));
        // Not written: as the base has them. The ground is darker than the terminal's own in both built-ins, the rules
        // fainter than the separators
        let t = resolve("dim", &d, &mut vec![], &mut bad).unwrap();
        assert_eq!((t.pal.back, t.pal.rule), (Color::Rgb(0x18, 0x18, 0x25), Color::Rgb(0x45, 0x47, 0x5A)));
        assert_eq!((LIGHT.back, LIGHT.rule), (Color::Rgb(0xE6, 0xE9, 0xEF), Color::Rgb(0xBC, 0xC0, 0xCC)));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn every_token_has_a_distinct_name() {
        let mut p = LIGHT;
        let names: Vec<&str> = tokens(&mut p).iter().map(|x| x.1).collect();
        for (i, n) in names.iter().enumerate() {
            assert!(!names[i + 1..].contains(n), "{n}");
            assert!(!["series", "parts", "heat", "base", "dark"].contains(n));
        }
    }
}
