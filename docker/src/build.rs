//! Building an image from a Dockerfile, without a daemon: each `FROM` starts a stage as a copy of its base image's
//! root folder (pulled first when the store has none), `COPY` and `ADD` bring files in from the build context, a
//! named context or an earlier stage, `RUN` runs a command in the stage's root with the host network (so package
//! managers and `cargo` can download), and `ENV`, `WORKDIR`, `USER`, `EXPOSE`, `VOLUME`, `CMD` and `ENTRYPOINT`
//! become the image's configuration. The last stage becomes the image named by the tag.
//!
//! Not done yet (marked `shortcut:` where it matters): `RUN --mount`, `ADD` from a URL, `HEALTHCHECK`, `ONBUILD`,
//! heredocs, and running as another user (the build runs as root inside its user namespace).

use crate::image::{self, ImageConfig};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub struct Options {
    pub dockerfile: PathBuf,
    pub context: PathBuf,
    /// The image name to store the result under, such as `rustclad:latest`.
    pub tag: String,
    /// Extra named contexts, for `COPY --from=name` (`docker build --build-context name=path`).
    pub contexts: BTreeMap<String, PathBuf>,
    /// `--build-arg` values.
    pub args: BTreeMap<String, String>,
}

struct Instruction {
    keyword: String,
    rest: String,
    line: usize,
}

/// Instructions with continuation lines joined and comments and blank lines dropped.
fn parse(text: &str) -> Vec<Instruction> {
    let mut out = Vec::new();
    let mut pending: Option<(String, usize)> = None;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || (trimmed.is_empty() && pending.is_none()) {
            continue;
        }
        let (mut buffer, start) = pending.take().unwrap_or((String::new(), i + 1));
        let (body, more) = match trimmed.strip_suffix('\\') {
            Some(b) => (b.trim_end(), true),
            None => (trimmed, false),
        };
        if !buffer.is_empty() {
            buffer.push(' ');
        }
        buffer.push_str(body);
        if more {
            pending = Some((buffer, start));
            continue;
        }
        let buffer = buffer.trim().to_string();
        if buffer.is_empty() {
            continue;
        }
        let (keyword, rest) = buffer.split_once(char::is_whitespace).unwrap_or((buffer.as_str(), ""));
        out.push(Instruction { keyword: keyword.to_ascii_uppercase(), rest: rest.trim().to_string(), line: start });
    }
    if let Some((buffer, start)) = pending {
        let (keyword, rest) = buffer.split_once(char::is_whitespace).unwrap_or((buffer.as_str(), ""));
        out.push(Instruction { keyword: keyword.to_ascii_uppercase(), rest: rest.trim().to_string(), line: start });
    }
    out
}

/// `$NAME`, `${NAME}`, `${NAME:-default}` and `${NAME:+alternative}` replaced from `vars`.
fn subst(text: &str, vars: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && chars.get(i + 1) == Some(&'$') {
            out.push('$');
            i += 2;
            continue;
        }
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'{')
            && let Some(end) = chars[i + 2..].iter().position(|c| *c == '}')
        {
            let body: String = chars[i + 2..i + 2 + end].iter().collect();
            let (name, op) = match body.find(":-").or_else(|| body.find(":+")) {
                Some(at) => {
                    (body[..at].to_string(), Some((body[at + 1..at + 2].to_string(), body[at + 2..].to_string())))
                }
                None => (body.clone(), None),
            };
            let value = vars.get(&name).cloned().unwrap_or_default();
            match op {
                Some((kind, word)) if kind == "-" => out.push_str(if value.is_empty() { &word } else { &value }),
                Some((_, word)) => {
                    if !value.is_empty() {
                        out.push_str(&word)
                    }
                }
                None => out.push_str(&value),
            }
            i += end + 3;
            continue;
        }
        let name: String = chars[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
        if name.is_empty() {
            out.push('$');
            i += 1;
        } else {
            out.push_str(vars.get(&name).map(String::as_str).unwrap_or(""));
            i += 1 + name.len();
        }
    }
    out
}

/// Words split on spaces, with double and single quotes grouping and removed.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            (None, c) => current.push(c),
        }
    }
    if any || !current.is_empty() {
        out.push(current);
    }
    out
}

/// A JSON array of strings (the exec form), or the text itself as one shell command.
fn command(rest: &str) -> Vec<String> {
    if rest.starts_with('[')
        && let Ok(list) = serde_json::from_str::<Vec<String>>(rest)
    {
        return list;
    }
    vec!["/bin/sh".into(), "-c".into(), rest.to_string()]
}

/// Glob matching where `*` and `?` stay inside one path segment and `**` crosses them.
fn glob(pattern: &[char], text: &[char]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some('*') if pattern.get(1) == Some(&'*') => {
            let rest = &pattern[2..];
            let rest = if rest.first() == Some(&'/') { &rest[1..] } else { rest };
            (0..=text.len()).any(|i| glob(rest, &text[i..]))
        }
        Some('*') => (0..=text.len()).any(|i| glob(&pattern[1..], &text[i..]) && text[..i].iter().all(|c| *c != '/')),
        Some('?') => text.first().is_some_and(|c| *c != '/') && glob(&pattern[1..], &text[1..]),
        Some(p) => text.first() == Some(p) && glob(&pattern[1..], &text[1..]),
    }
}

fn matches(pattern: &str, path: &str) -> bool {
    glob(&pattern.chars().collect::<Vec<_>>(), &path.chars().collect::<Vec<_>>())
}

/// The context's `.dockerignore`: patterns relative to the context root, `!` to take something back in.
struct Ignore(Vec<(String, bool)>);

impl Ignore {
    fn read(context: &Path) -> Ignore {
        let text = fs::read_to_string(context.join(".dockerignore")).unwrap_or_default();
        Ignore(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| match l.strip_prefix('!') {
                    Some(p) => (p.trim_start_matches('/').trim_end_matches('/').to_string(), true),
                    None => (l.trim_start_matches('/').trim_end_matches('/').to_string(), false),
                })
                .collect(),
        )
    }

    fn ignored(&self, rel: &str) -> bool {
        let mut result = false;
        for (pattern, negate) in &self.0 {
            let mut hit = matches(pattern, rel);
            let mut at = rel;
            while !hit && let Some(i) = at.rfind('/') {
                at = &at[..i];
                hit = matches(pattern, at);
            }
            if hit {
                result = !negate;
            }
        }
        result
    }
}

fn clean(path: &str) -> io::Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in Path::new(path.trim_start_matches('/')).components() {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{path} leaves the build folder"))),
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) -> io::Result<()> {
    let _ = fs::remove_file(at);
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn link(_target: &Path, _at: &Path) -> io::Result<()> {
    Ok(())
}

/// Copies a file, a symbolic link or a folder's contents; `rel` is the path inside the source's root, for the ignore list.
fn copy_into(src: &Path, dest: &Path, rel: &str, ignore: Option<&Ignore>) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        return link(&fs::read_link(src)?, dest);
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let _ = fs::set_permissions(dest, meta.permissions());
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if ignore.is_some_and(|i| i.ignored(&child)) {
                continue;
            }
            copy_into(&entry.path(), &dest.join(&name), &child, ignore)?;
        }
        return Ok(());
    }
    if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.is_symlink() || dest.is_file() {
            fs::remove_file(dest)?;
        }
        fs::copy(src, dest)?;
    }
    Ok(())
}

struct Stage {
    name: Option<String>,
    root: PathBuf,
    config: ImageConfig,
    env: BTreeMap<String, String>,
    args: BTreeMap<String, String>,
    workdir: String,
}

impl Stage {
    fn vars(&self) -> BTreeMap<String, String> {
        let mut vars = self.args.clone();
        vars.extend(self.env.clone());
        vars
    }

    fn path(&self, text: &str) -> io::Result<PathBuf> {
        let absolute = if text.starts_with('/') {
            text.to_string()
        } else {
            format!("{}/{text}", self.workdir.trim_end_matches('/'))
        };
        Ok(self.root.join(clean(&absolute)?))
    }
}

fn env_map(list: &[String]) -> BTreeMap<String, String> {
    list.iter().filter_map(|e| e.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    copy_into(from, to, "", None)
}

#[cfg(target_os = "linux")]
fn run_in(stage: &Stage, rest: &str, serial: usize, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    use crate::spec::{Container, Network};
    let mut rest = rest;
    while let Some(flag) = rest.strip_prefix("--") {
        let end = flag.find(char::is_whitespace).unwrap_or(flag.len());
        rest = flag[end..].trim_start();
    }
    let mut env = stage.vars();
    env.entry("PATH".into()).or_insert_with(|| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    env.entry("HOME".into()).or_insert_with(|| "/root".into());
    let resolv = stage.root.join("etc/resolv.conf");
    if !resolv.exists() {
        let _ = fs::create_dir_all(stage.root.join("etc"));
        let _ = fs::copy("/etc/resolv.conf", &resolv);
    }
    let spec = Container {
        name: format!("build-{}-{serial}", std::process::id()),
        image: stage.root.to_string_lossy().into_owned(),
        command: command(rest),
        env,
        workdir: if stage.workdir.is_empty() { "/".into() } else { stage.workdir.clone() },
        hostname: "build".into(),
        network: Network::Host,
        read_only: false,
        ..Default::default()
    };
    log(&format!("RUN {rest}"));
    match crate::linux::run(&spec) {
        Ok(0) => Ok(()),
        Ok(code) => Err(format!("RUN {rest} exited with {code}")),
        Err(e) => Err(format!("RUN {rest}: {e}")),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_in(_: &Stage, rest: &str, _: usize, _: &mut dyn FnMut(&str)) -> Result<(), String> {
    Err(format!("RUN {rest}: running commands needs Linux"))
}

fn expand(base: &Path, pattern: &str) -> io::Result<Vec<PathBuf>> {
    let relative = clean(pattern)?;
    if !pattern.contains(['*', '?']) {
        return Ok(vec![base.join(relative)]);
    }
    let parent = relative.parent().map(Path::to_path_buf).unwrap_or_default();
    let last = relative.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out = Vec::new();
    for entry in fs::read_dir(base.join(&parent))? {
        let entry = entry?;
        if matches(&last, &entry.file_name().to_string_lossy()) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

fn copy_step(
    stage: &Stage,
    stages: &[Stage],
    options: &Options,
    ignore: &Ignore,
    rest: &str,
    add: bool,
) -> Result<(), String> {
    let mut from: Option<String> = None;
    let mut list = Vec::new();
    for word in words(&subst(rest, &stage.vars())) {
        if let Some(v) = word.strip_prefix("--from=") {
            from = Some(v.to_string());
        } else if word.starts_with("--") {
        } else {
            list.push(word);
        }
    }
    let list = if rest.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<String>>(rest).unwrap_or(list)
    } else {
        list
    };
    if list.len() < 2 {
        return Err(format!("{} needs a source and a destination", if add { "ADD" } else { "COPY" }));
    }
    let (sources, dest) = list.split_at(list.len() - 1);
    let dest_text = &dest[0];
    let base: PathBuf = match &from {
        Some(name) => {
            if let Some(path) = options.contexts.get(name) {
                path.clone()
            } else if let Some(s) = stages.iter().find(|s| s.name.as_deref() == Some(name.as_str())) {
                s.root.clone()
            } else if let Some(s) = name.parse::<usize>().ok().and_then(|i| stages.get(i)) {
                s.root.clone()
            } else {
                return Err(format!("COPY --from={name}: no such stage or build context"));
            }
        }
        None => options.context.clone(),
    };
    let use_ignore = from.is_none();
    let target = stage.path(dest_text).map_err(|e| e.to_string())?;
    let into_dir = dest_text.ends_with('/') || sources.len() > 1 || sources.iter().any(|s| s.contains(['*', '?']));
    for source in sources {
        let found = expand(&base, source).map_err(|e| format!("{source}: {e}"))?;
        if found.is_empty() {
            return Err(format!("{source}: nothing matches"));
        }
        for path in found {
            let rel = path.strip_prefix(&base).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            if use_ignore && ignore.ignored(&rel) {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("{source}: {e}"))?;
            let name = path.file_name().map(|n| n.to_owned()).unwrap_or_default();
            if add && meta.is_file() && into_dir_or_dir(dest_text, into_dir) && is_archive(&path) {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                let bytes = fs::read(&path).map_err(|e| e.to_string())?;
                let result = if bytes.starts_with(&[0x1f, 0x8b]) {
                    image::unpack(&mut extras::flate::read::GzDecoder::new(bytes.as_slice()), &target)
                } else {
                    image::unpack(&mut bytes.as_slice(), &target)
                };
                result.map_err(|e| format!("{source}: {e}"))?;
                continue;
            }
            let at = if meta.is_dir() {
                target.clone()
            } else if into_dir {
                target.join(&name)
            } else {
                target.clone()
            };
            let ignore_ref = if use_ignore { Some(ignore) } else { None };
            copy_into(&path, &at, &rel, ignore_ref).map_err(|e| format!("{source}: {e}"))?;
        }
    }
    Ok(())
}

fn into_dir_or_dir(dest: &str, into_dir: bool) -> bool {
    into_dir || dest.ends_with('/')
}

fn is_archive(path: &Path) -> bool {
    let name = path.to_string_lossy().to_ascii_lowercase();
    name.ends_with(".tar") || name.ends_with(".tar.gz") || name.ends_with(".tgz")
}

fn pairs(text: &str, vars: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let parts = words(text);
    if parts.iter().all(|p| p.contains('=')) {
        return parts.iter().filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), subst(v, vars))).collect();
    }
    match text.split_once(char::is_whitespace) {
        Some((k, v)) => vec![(k.to_string(), subst(v.trim(), vars))],
        None => Vec::new(),
    }
}

/// Builds the image and returns its root folder. `log` receives one line for each step.
pub fn build(options: &Options, log: &mut dyn FnMut(&str)) -> Result<PathBuf, String> {
    if options.tag.trim().is_empty() {
        return Err("name the image with a tag".into());
    }
    let text = fs::read_to_string(&options.dockerfile).map_err(|e| format!("{}: {e}", options.dockerfile.display()))?;
    let instructions = parse(&text);
    let ignore = Ignore::read(&options.context);
    let work = image::store().join("build").join(format!("{}", std::process::id()));
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let result = run_steps(options, &instructions, &ignore, &work, log);
    let _ = fs::remove_dir_all(&work);
    result
}

fn run_steps(
    options: &Options,
    instructions: &[Instruction],
    ignore: &Ignore,
    work: &Path,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let mut stages: Vec<Stage> = Vec::new();
    let mut global: BTreeMap<String, String> = BTreeMap::new();
    for (serial, step) in instructions.iter().enumerate() {
        let at = |e: String| format!("Dockerfile line {}: {e}", step.line);
        if step.keyword == "ARG" && stages.is_empty() {
            for (k, v) in pairs(&step.rest, &global) {
                let value = options.args.get(&k).cloned().unwrap_or(v);
                global.insert(k, value);
            }
            continue;
        }
        if step.keyword == "FROM" {
            let mut parts: Vec<String> =
                words(&subst(&step.rest, &global)).into_iter().filter(|w| !w.starts_with("--")).collect();
            let name = match parts.iter().position(|p| p.eq_ignore_ascii_case("as")) {
                Some(i) if i + 1 < parts.len() => {
                    let n = parts[i + 1].clone();
                    parts.truncate(i);
                    Some(n)
                }
                _ => None,
            };
            let reference = parts.first().cloned().ok_or_else(|| at("FROM names no image".into()))?;
            log(&format!("FROM {reference}"));
            let root = work.join(format!("stage-{}", stages.len())).join("root");
            let mut config = ImageConfig::default();
            if let Some(base) = stages.iter().find(|s| s.name.as_deref() == Some(reference.as_str())) {
                copy_tree(&base.root, &root).map_err(|e| at(e.to_string()))?;
                config = base.config.clone();
            } else if reference == "scratch" {
                fs::create_dir_all(&root).map_err(|e| at(e.to_string()))?;
            } else {
                let stored = image::store_name(&reference);
                let base = image::image_root(&stored).map_err(|e| at(e.to_string()))?;
                if !base.is_dir() {
                    log(&format!("pulling {reference}"));
                    crate::registry::pull(&reference).map_err(at)?;
                }
                copy_tree(&base, &root).map_err(|e| at(e.to_string()))?;
                config = image::load_config(&stored);
            }
            let env = env_map(&config.env);
            let workdir = config.workdir.clone();
            stages.push(Stage { name, root, config, env, args: global.clone(), workdir });
            continue;
        }
        let last = stages.len().checked_sub(1).ok_or_else(|| at(format!("{} comes before FROM", step.keyword)))?;
        let (done, rest) = stages.split_at_mut(last);
        let stage = &mut rest[0];
        let vars = stage.vars();
        match step.keyword.as_str() {
            "RUN" => run_in(stage, &step.rest, serial, log).map_err(at)?,
            "COPY" | "ADD" => {
                log(&format!("{} {}", step.keyword, step.rest));
                copy_step(stage, done, options, ignore, &step.rest, step.keyword == "ADD").map_err(at)?
            }
            "ENV" => {
                for (k, v) in pairs(&step.rest, &vars) {
                    stage.env.insert(k, v);
                }
            }
            "ARG" => {
                for (k, v) in pairs(&step.rest, &vars) {
                    let value = options.args.get(&k).cloned().unwrap_or(v);
                    stage.args.insert(k, value);
                }
                if !step.rest.contains('=')
                    && let Some(value) = options.args.get(step.rest.trim())
                {
                    stage.args.insert(step.rest.trim().to_string(), value.clone());
                }
            }
            "WORKDIR" => {
                let path = subst(&step.rest, &vars);
                let absolute = if path.starts_with('/') {
                    path
                } else {
                    format!("{}/{path}", stage.workdir.trim_end_matches('/'))
                };
                fs::create_dir_all(stage.root.join(clean(&absolute).map_err(|e| at(e.to_string()))?))
                    .map_err(|e| at(e.to_string()))?;
                stage.workdir = absolute;
            }
            "USER" => stage.config.user = subst(&step.rest, &vars),
            "EXPOSE" => {
                for port in words(&subst(&step.rest, &vars)) {
                    if let Some(p) = port.split('/').next().and_then(|p| p.parse::<u16>().ok()) {
                        stage.config.exposed.push(p);
                    }
                }
            }
            "VOLUME" => {
                let list = if step.rest.starts_with('[') {
                    serde_json::from_str::<Vec<String>>(&step.rest).unwrap_or_default()
                } else {
                    words(&subst(&step.rest, &vars))
                };
                for v in list {
                    if let Ok(p) = clean(&v) {
                        let _ = fs::create_dir_all(stage.root.join(p));
                    }
                    stage.config.volumes.push(v);
                }
            }
            "CMD" => stage.config.cmd = command(&step.rest),
            "ENTRYPOINT" => {
                stage.config.entrypoint = command(&step.rest);
                stage.config.cmd.clear();
            }
            "LABEL" | "MAINTAINER" | "SHELL" | "STOPSIGNAL" | "HEALTHCHECK" | "ONBUILD" => {}
            other => return Err(at(format!("{other} is not an instruction"))),
        }
    }
    let mut last = stages.pop().ok_or("the Dockerfile has no FROM")?;
    last.config.env = last.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    last.config.workdir = last.workdir.clone();
    let name = image::store_name(&options.tag);
    let target = image::image_root(&name).map_err(|e| e.to_string())?;
    let dir = target.parent().ok_or("the image has no folder")?.to_path_buf();
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::rename(&last.root, &target).map_err(|e| e.to_string())?;
    image::save_config(&name, &last.config).map_err(|e| e.to_string())?;
    let digest = {
        use extras::sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(serde_json::to_vec(&last.config).unwrap_or_default());
        h.update(options.tag.as_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let _ = fs::write(dir.join("digest"), digest);
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_joined_and_comments_dropped() {
        let list = parse("# c\nFROM a AS b\nRUN one \\\n   && two\n\nCOPY . /x\n");
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].keyword, "RUN");
        assert_eq!(list[1].rest, "one && two");
        assert_eq!(list[1].line, 3);
    }

    #[test]
    fn variables_are_replaced() {
        let mut vars = BTreeMap::new();
        vars.insert("A".to_string(), "x".to_string());
        assert_eq!(subst("$A-${A}-${B:-d}-${A:+y}-\\$A", &vars), "x-x-d-y-$A");
    }

    #[test]
    fn exec_and_shell_forms() {
        assert_eq!(command("[\"a\", \"b\"]"), vec!["a", "b"]);
        assert_eq!(command("a b"), vec!["/bin/sh", "-c", "a b"]);
        assert_eq!(words("a \"b c\" d"), vec!["a", "b c", "d"]);
    }

    #[test]
    fn ignore_patterns() {
        let ignore = Ignore(vec![("target".into(), false), ("**/*.log".into(), false), ("keep.log".into(), true)]);
        assert!(ignore.ignored("target"));
        assert!(ignore.ignored("target/debug/x"));
        assert!(ignore.ignored("a/b/c.log"));
        assert!(!ignore.ignored("keep.log"));
        assert!(!ignore.ignored("src/main.rs"));
    }

    #[test]
    fn a_stage_copies_from_another_and_sets_the_config() {
        let dir = std::env::temp_dir().join(format!("minis-build-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ctx/src")).unwrap();
        fs::write(dir.join("ctx/src/a.txt"), "hi").unwrap();
        fs::write(dir.join("ctx/Dockerfile"), "FROM scratch AS one\nCOPY src /data/\nWORKDIR /data\nFROM scratch\nCOPY --from=one /data/a.txt /out/a.txt\nENV K=v\nEXPOSE 80\nENTRYPOINT [\"/a\"]\nCMD [\"x\"]\n").unwrap();
        unsafe { std::env::set_var("MINIS_HOME", dir.join("home")) };
        let options = Options {
            dockerfile: dir.join("ctx/Dockerfile"),
            context: dir.join("ctx"),
            tag: "t:1".into(),
            contexts: BTreeMap::new(),
            args: BTreeMap::new(),
        };
        let root = build(&options, &mut |_| {}).unwrap();
        assert_eq!(fs::read_to_string(root.join("out/a.txt")).unwrap(), "hi");
        let config = image::load_config("t-1");
        assert_eq!(config.env, vec!["K=v".to_string()]);
        assert_eq!(config.exposed, vec![80]);
        assert_eq!(config.entrypoint, vec!["/a".to_string()]);
        assert_eq!(config.cmd, vec!["x".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
