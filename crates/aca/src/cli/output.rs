//! The CLI and aca.core's read_ref tool share one set of selectors. Consume values in
//! order so a literal search for a flag such as "--file" can never trigger an export.
use super::*;
use aca_records::dialog::{self, View};

enum Selection<'a> {
    Read(View<'a>),
    File,
    Tail(usize),
}

fn positive(s: &str) -> Res<usize> {
    s.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| tr!("需要正整数，收到 {s}", "expected a positive integer, got {s}"))
}

pub(super) fn run(store: &Store, cfg: &config::Config, args: Args) -> Res<i32> {
    let mut id = Args(vec![]);
    let mut choice = None;
    let mut fold = false;
    let mut args = args.0.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| tr!("{arg} 后面需要一个值", "{arg} needs a value after it"));
        let selection = match arg {
            "--recent" => Selection::Read(View::Recent),
            "--turns" => {
                let spec = value()?;
                Selection::Read(match spec.split_once("..") {
                    Some((a, b)) => View::Range(positive(a)?, positive(b)?),
                    None => View::Last(
                        positive(spec)
                            .map_err(|_| tr!("--turns 要一个正整数或范围 A..B", "--turns needs a positive integer or a range A..B"))?,
                    ),
                })
            }
            "--first" => Selection::Read(View::First(positive(value()?)?)),
            "--search" => Selection::Read(View::Search(value()?)),
            "--files" => Selection::Read(View::Files),
            "--summary" => Selection::Read(View::Summary(value()?)),
            "--file" => Selection::File,
            "--tail" => Selection::Tail(value()?.parse::<usize>().map_err(|e| e.to_string())?),
            "--fold-summaries" if !fold => {
                fold = true;
                continue;
            }
            "--json" => continue, // Legacy output always returns text.
            _ if !arg.starts_with('-') && id.0.is_empty() => {
                id.0.push(arg.to_owned());
                continue;
            }
            _ => return Err(tr!("无法识别的参数 {arg}", "unrecognized argument {arg}")),
        };
        if choice.replace(selection).is_some() {
            return Err(t!("一次只能选一种读取方式", "choose only one output selector").into());
        }
    }
    if fold && !matches!(choice, Some(Selection::Read(View::First(_) | View::Last(_) | View::Range(..) | View::Recent))) {
        return Err(t!("--fold-summaries 需配合 --turns 或 --first 使用", "use --fold-summaries with --turns or --first").into());
    }
    let s = store.get(&id.id()?)?;
    match choice {
        Some(Selection::Read(view)) => {
            let text = dialog::read_view(cfg, &s, view, fold, !store.is_owner())?;
            if matches!(view, View::Summary(_)) {
                println!("{text}");
            } else {
                print!("{text}");
            }
        }
        Some(Selection::File) => println!("{}", dialog::text_file(cfg, &s)?),
        Some(Selection::Tail(n)) => {
            let last = runtime::load(&s.id).last;
            print!("{}", last.chars().skip(last.chars().count().saturating_sub(n)).collect::<String>());
        }
        None => {
            let last = runtime::load(&s.id).last;
            if !print::reply(&last) {
                print!("{last}");
            }
        }
    }
    Ok(0)
}
