//! Application discovery: `.desktop` parsing, Exec handling and ranking.

use super::*;

/// One launchable entry. `argv` is already split and field codes are removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopApp {
    pub name: String,
    pub exec: String,
    pub argv: Vec<String>,
    pub search: String,
    pub terminal: bool,
    /// Launch working directory (`WorkingDirectory=`), absolute once loaded.
    pub workdir: Option<PathBuf>,
    /// Pre-lowercased characters for zero-allocation fuzzy searching.
    pub name_lower: Vec<char>,
    /// Pre-lowercased characters for zero-allocation fuzzy searching.
    pub search_lower: Vec<char>,
}

pub(super) fn terminal_argv_for(terminal: &str, command: &[String]) -> Vec<String> {
    let mut args = vec![terminal.to_owned(), "-e".to_owned()];
    args.extend(command.iter().cloned());
    args
}

impl DesktopApp {
    pub(super) fn new(name: String, exec: String, search: String, terminal: bool) -> Self {
        let argv = split_exec(&exec);
        let name_lower = name.chars().flat_map(char::to_lowercase).collect();
        let search_lower = search.chars().flat_map(char::to_lowercase).collect();
        Self {
            name,
            exec,
            argv,
            search,
            terminal,
            workdir: None,
            name_lower,
            search_lower,
        }
    }

    pub(super) fn launch(&self) {
        if self.argv.is_empty() {
            return;
        }
        let mut argv = if self.terminal {
            terminal_argv_for(crate::config::terminal_program(), &self.argv)
        } else {
            self.argv.clone()
        };
        let Some(program) = argv.first().cloned() else {
            return;
        };
        argv.remove(0);
        let mut command = Command::new(program);
        command.args(argv);
        if let Some(dir) = &self.workdir {
            if dir.is_dir() {
                command.current_dir(dir);
            }
        }
        // Keep the handle and wait for it: a dropped `Child` is never reaped
        // and stays `<defunct>` for as long as this process lives.
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => crate::network::reap_in_background(child),
            Err(error) => eprintln!("rwm: could not launch {:?}: {error}", self.name),
        }
    }
}

/// Parse the `[Desktop Entry]` group of a freedesktop `.desktop` file.
pub(crate) fn parse_desktop_entry(content: &str) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut kind = None;
    let mut name = None;
    let mut localized_names = Vec::new();
    let mut generic = None;
    let mut keywords = None;
    let mut comment = None;
    let mut exec = None;
    let mut try_exec = None;
    let mut hidden = false;
    let mut terminal = false;
    let mut workdir: Option<String> = None;
    let mut only_show_in: Vec<String> = Vec::new();
    let mut not_show_in: Vec<String> = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Type" => kind = Some(value.to_owned()),
            "Name" => name = Some(value.to_owned()),
            k if k.starts_with("Name[") && k.ends_with(']') => {
                localized_names.push((k[5..k.len() - 1].to_owned(), value.to_owned()));
            }
            "GenericName" => generic = Some(value.to_owned()),
            "Keywords" => keywords = Some(value.to_owned()),
            "Comment" => comment = Some(value.to_owned()),
            "Exec" => exec = Some(value.to_owned()),
            "TryExec" => try_exec = Some(value.to_owned()),
            "Hidden" | "NoDisplay" => hidden |= is_true(value),
            "Terminal" => terminal = is_true(value),
            "WorkingDirectory" => workdir = Some(value.to_owned()),
            "OnlyShowIn" => only_show_in = split_list(value),
            "NotShowIn" => not_show_in = split_list(value),
            _ => {}
        }
    }

    if kind.as_deref().is_some_and(|kind| kind != "Application") || hidden {
        return None;
    }
    if let Some(try_exec) = try_exec {
        if !try_exec.is_empty() && !executable_exists(&try_exec) {
            return None;
        }
    }
    if !only_show_in.is_empty() {
        let current = desktop_names();
        if !current.is_empty()
            && !only_show_in
                .iter()
                .any(|v| current.iter().any(|c| eq_ignore(v, c)))
        {
            return None;
        }
    }
    if !not_show_in.is_empty() {
        let current = desktop_names();
        if not_show_in
            .iter()
            .any(|v| current.iter().any(|c| eq_ignore(v, c)))
        {
            return None;
        }
    }

    let mut name = name?;
    for locale in locale_candidates() {
        if let Some((_, localized)) = localized_names
            .iter()
            .find(|(key, _)| eq_ignore(key, &locale))
        {
            name = localized.clone();
            break;
        }
    }

    let raw_exec = expand_exec(&exec?);
    if name.is_empty() || raw_exec.is_empty() || split_exec(&raw_exec).is_empty() {
        return None;
    }

    let search = [name.as_str(), generic.as_deref().unwrap_or(""), &raw_exec]
        .iter()
        .copied()
        .chain(keywords.as_deref())
        .chain(comment.as_deref())
        .collect::<Vec<_>>()
        .join(" ");

    let mut app = DesktopApp::new(name, raw_exec, search, terminal);
    app.workdir = workdir.filter(|v| !v.is_empty()).map(PathBuf::from);
    Some(app)
}

pub(super) fn is_true(value: &str) -> bool {
    eq_ignore(value, "true")
}

pub(super) fn eq_ignore(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

pub(super) fn split_list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn desktop_names() -> Vec<String> {
    env::var("XDG_CURRENT_DESKTOP")
        .map(|value| split_list(&value))
        .unwrap_or_default()
}

pub(super) fn locale_candidates() -> Vec<String> {
    let raw = env::var("LC_MESSAGES")
        .or_else(|_| env::var("LANG"))
        .unwrap_or_default();
    let locale = raw.split('.').next().unwrap_or("").replace('-', "");
    let mut out = Vec::new();
    if !locale.is_empty() {
        out.push(locale.clone());
        if let Some((language, _)) = locale.split_once('_') {
            out.push(language.to_owned());
        }
    }
    out
}

/// Remove freedesktop field codes. The menu launches apps without file or URL
/// arguments, so `%f`, `%U`, etc. all disappear; `%%` becomes a literal `%`.
pub(crate) fn expand_exec(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    let mut skip_space = false;
    while let Some(c) = chars.next() {
        if skip_space && c.is_whitespace() {
            skip_space = false;
            continue;
        }
        skip_space = false;
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {
                skip_space = true;
            }
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out.trim().to_owned()
}

/// Split an Exec value into argv without invoking a shell. Per the desktop
/// entry specification only double quotes group arguments (single quotes
/// are ordinary characters, so `Don't` stays intact); a backslash escapes
/// the next character literally.
pub(crate) fn split_exec(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut started = false;

    for c in command.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            started = true;
            continue;
        }
        if c == '\\' {
            escaped = true;
            started = true;
            continue;
        }
        if c == '"' {
            quoted = !quoted;
            started = true;
            continue;
        }
        if c.is_whitespace() && !quoted {
            if started {
                args.push(std::mem::take(&mut current));
                started = false;
            }
            continue;
        }
        current.push(c);
        started = true;
    }
    if started {
        args.push(current);
    }
    args
}

/// Subsequence score with bonuses for prefix, word-start and adjacent matches.
/// `None` means the query does not match.
///
/// **Performance:** Takes pre-lowercased `&[char]` slices to guarantee zero
/// allocations during the hot path (keystroke evaluation).
pub(crate) fn fuzzy_score(haystack: &[char], needle: &[char]) -> Option<u32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 0u32;
    let mut next = 0usize;
    let mut previous_match = false;

    for (i, &c) in haystack.iter().enumerate() {
        if c != needle[next] {
            previous_match = false;
            continue;
        }
        score += 10;
        if i == 0 {
            score += 20;
        }
        if previous_match {
            score += 15;
        }
        if i > 0 && !haystack[i - 1].is_alphanumeric() {
            score += 12;
        }
        previous_match = true;
        next += 1;
        if next == needle.len() {
            return Some(score);
        }
    }
    None
}

pub(super) fn executable_exists(name: &str) -> bool {
    if name.contains('/') {
        is_executable(Path::new(name))
    } else {
        find_in_path(name).is_some()
    }
}

pub(super) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub(super) fn unique_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    dirs.into_iter()
        .filter(|dir| seen.insert(dir.clone()))
        .collect()
}

pub(super) fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match env::var_os("XDG_DATA_HOME") {
        Some(home) => dirs.push(PathBuf::from(home).join("applications")),
        None => {
            if let Some(home) = env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join(".local/share/applications"));
            }
        }
    }
    match env::var_os("XDG_DATA_DIRS") {
        Some(value) => {
            for dir in env::split_paths(&value) {
                dirs.push(dir.join("applications"));
            }
        }
        None => {
            dirs.push(PathBuf::from("/usr/local/share/applications"));
            dirs.push(PathBuf::from("/usr/share/applications"));
        }
    }
    unique_dirs(dirs)
}

/// Load desktop applications from every XDG data directory.
pub fn load_desktop_apps() -> Vec<DesktopApp> {
    load_apps_from_dirs(&application_dirs())
}

/// Load from explicit roots (user dir first, so it shadows by desktop ID).
/// Directories are walked recursively; an entry's desktop ID is its
/// relative path with `/` replaced by `-`, so `sub/foo.desktop` does not
/// shadow a top-level `foo.desktop`. Display-name collisions are kept:
/// distinct applications may share a name.
pub(super) fn load_apps_from_dirs(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        collect_desktop_files(dir, dir, &mut seen_ids, &mut apps);
    }
    apps
}

pub(super) fn collect_desktop_files(
    base: &Path,
    dir: &Path,
    seen_ids: &mut HashSet<String>,
    apps: &mut Vec<DesktopApp>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            collect_desktop_files(base, &path, seen_ids, apps);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(base) else {
            continue;
        };
        // Insert before parsing so a Hidden=true entry in a higher-priority
        // directory shadows the same ID below it, per the specification.
        if !seen_ids.insert(rel.to_string_lossy().replace('/', "-")) {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut content = String::new();
        if file
            .take((MAX_DESKTOP_ENTRY_BYTES + 1) as u64)
            .read_to_string(&mut content)
            .is_err()
            || content.len() > MAX_DESKTOP_ENTRY_BYTES
        {
            continue;
        }
        let Some(mut app) = parse_desktop_entry(&content) else {
            continue;
        };
        if let Some(wd) = &app.workdir {
            if !wd.is_absolute() {
                app.workdir = path.parent().map(|parent| parent.join(wd));
            }
        }
        apps.push(app);
    }
}

/// Load PATH executables for the classic dmenu_run replacement mode.
pub fn load_path_commands() -> Vec<DesktopApp> {
    let Some(path) = env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut apps = Vec::new();

    for dir in env::split_paths(&path) {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_executable(&path) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') || !seen.insert(name.to_owned()) {
                continue;
            }
            apps.push(DesktopApp::new(
                name.to_owned(),
                name.to_owned(),
                name.to_owned(),
                false,
            ));
        }
    }
    apps
}

pub(super) fn ranked_indices(apps: &[DesktopApp], query: &[char]) -> Vec<usize> {
    let mut scored: Vec<(u32, usize)> = apps
        .iter()
        .enumerate()
        .filter_map(|(i, app)| {
            let score = fuzzy_score(&app.name_lower, query)
                .map(|score| score.saturating_add(1000))
                .or_else(|| fuzzy_score(&app.search_lower, query))?;
            Some((score, i))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            // Zero-allocation tie-breaker using pre-computed lowercase chars
            .then_with(|| apps[a.1].name_lower.cmp(&apps[b.1].name_lower))
            .then_with(|| apps[a.1].name.cmp(&apps[b.1].name))
    });
    scored.into_iter().map(|(_, i)| i).collect()
}
