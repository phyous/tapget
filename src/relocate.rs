use crate::{run, walk};
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn replacements(prefix: &Path, deps: &[String]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let prefix = prefix.display().to_string();
    let perl = if deps.iter().any(|d| d == "perl") {
        format!("{prefix}/opt/perl/bin/perl")
    } else {
        "/usr/bin/perl".to_string()
    };
    let mut pairs = vec![
        (
            "@@HOMEBREW_CELLAR@@".to_string(),
            format!("{prefix}/Cellar"),
        ),
        ("@@HOMEBREW_PREFIX@@".to_string(), prefix.clone()),
        ("@@HOMEBREW_REPOSITORY@@".to_string(), prefix.clone()),
        (
            "@@HOMEBREW_LIBRARY@@".to_string(),
            format!("{prefix}/Library"),
        ),
        ("@@HOMEBREW_PERL@@".to_string(), perl),
    ];
    if let Some(jdk) = deps.iter().find(|d| {
        d.strip_prefix("openjdk").is_some_and(|v| {
            v.is_empty()
                || v.strip_prefix('@')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
        })
    }) {
        pairs.push((
            "@@HOMEBREW_JAVA@@".to_string(),
            format!("{prefix}/opt/{jdk}/libexec"),
        ));
    }
    pairs
        .into_iter()
        .map(|(old, new)| (old.into_bytes(), new.into_bytes()))
        .collect()
}

fn replace_all(bytes: &[u8], replacements: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    'outer: while i < bytes.len() {
        for (old, new) in replacements {
            if bytes[i..].starts_with(old) {
                out.extend_from_slice(new);
                i += old.len();
                continue 'outer;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

const PLACEHOLDER: &[u8] = b"@@HOMEBREW_";

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_macho(bytes: &[u8]) -> bool {
    match bytes {
        [0xcf, 0xfa, 0xed, 0xfe, ..] | [0xce, 0xfa, 0xed, 0xfe, ..] => true,
        [0xca, 0xfe, 0xba, 0xbe, a, b, c, d, ..] => u32::from_be_bytes([*a, *b, *c, *d]) < 20,
        _ => false,
    }
}

pub fn relocate_keg(keg: &Path, prefix: &Path, deps: &[String]) -> Result<usize> {
    let replacements = replacements(prefix, deps);
    let mut unrelocated = 0;
    for path in walk(keg)? {
        if fs::symlink_metadata(&path)?.is_symlink() {
            continue;
        }
        let bytes = fs::read(&path)?;
        if !contains(&bytes, PLACEHOLDER) {
            continue;
        }
        if is_macho(&bytes) {
            relocate_macho(&path, &replacements)?;
            if contains(&fs::read(&path)?, PLACEHOLDER) {
                unrelocated += 1;
            }
        } else if bytes.starts_with(b"\x7fELF") {
            bail!(
                "{} is an ELF file that links to Homebrew paths, and tapget cannot relocate ELF files",
                path.display()
            );
        } else if !bytes.contains(&0) {
            let relocated = replace_all(&bytes, &replacements);
            if contains(&relocated, PLACEHOLDER) {
                unrelocated += 1;
            }
            with_writable(&path, || Ok(fs::write(&path, relocated)?))?;
        } else {
            unrelocated += 1;
        }
    }
    Ok(unrelocated)
}

fn relocate_macho(path: &Path, replacements: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
    let load_commands = run("otool", [OsStr::new("-l"), path.as_os_str()])?;
    let mut args = install_name_args(&load_commands, replacements);
    if args.is_empty() {
        return Ok(());
    }
    args.push(path.into());
    with_writable(path, || {
        run("install_name_tool", &args)?;
        run(
            "codesign",
            [
                OsStr::new("-f"),
                OsStr::new("-s"),
                OsStr::new("-"),
                OsStr::new("--preserve-metadata=entitlements,requirements,flags,runtime"),
                path.as_os_str(),
            ],
        )?;
        Ok(())
    })
}

fn install_name_args(load_commands: &str, replacements: &[(Vec<u8>, Vec<u8>)]) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut seen = HashSet::new();
    let mut cmd = "";
    for line in load_commands.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("cmd ") {
            cmd = name;
            continue;
        }
        let (flag, value) = match (cmd, line.split_once(' ')) {
            ("LC_ID_DYLIB", Some(("name", value))) => ("-id", value),
            (
                "LC_LOAD_DYLIB"
                | "LC_LOAD_WEAK_DYLIB"
                | "LC_REEXPORT_DYLIB"
                | "LC_LOAD_UPWARD_DYLIB",
                Some(("name", value)),
            ) => ("-change", value),
            ("LC_RPATH", Some(("path", value))) => ("-rpath", value),
            _ => continue,
        };
        let old = value.split(" (offset").next().unwrap_or(value);
        let new = replace_all(old.as_bytes(), replacements);
        if new == old.as_bytes() || !seen.insert((flag, old)) {
            continue;
        }
        args.push(flag.into());
        if flag != "-id" {
            args.push(old.into());
        }
        args.push(String::from_utf8_lossy(&new).into_owned().into());
    }
    args
}

fn with_writable<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let mode = fs::metadata(path)?.permissions().mode();
    fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200))?;
    let result = f();
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocates_text_placeholders_in_skip_relocation_bottles() {
        let keg = tempfile::tempdir().unwrap();
        fs::create_dir_all(keg.path().join("bin")).unwrap();
        let script = keg.path().join("bin/tool");
        fs::write(
            &script,
            "#!@@HOMEBREW_PREFIX@@/opt/node/bin/node\nrequire(\"@@HOMEBREW_CELLAR@@/tool/1.0/lib\")\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o555)).unwrap();
        let perl_script = keg.path().join("bin/run");
        fs::write(
            &perl_script,
            "#!@@HOMEBREW_PERL@@\nJAVA_HOME=@@HOMEBREW_JAVA@@\n",
        )
        .unwrap();

        assert_eq!(
            relocate_keg(keg.path(), Path::new("/p"), &["openjdk@21".to_string()]).unwrap(),
            0
        );

        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "#!/p/opt/node/bin/node\nrequire(\"/p/Cellar/tool/1.0/lib\")\n"
        );
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::read_to_string(&perl_script).unwrap(),
            "#!/usr/bin/perl\nJAVA_HOME=/p/opt/openjdk@21/libexec\n"
        );
    }

    #[test]
    fn builds_install_name_args_from_load_commands() {
        let load_commands = "\
/p/lib/libfoo.dylib:
Load command 3
          cmd LC_ID_DYLIB
      cmdsize 80
         name @@HOMEBREW_PREFIX@@/opt/foo/lib/libfoo.1.dylib (offset 24)
Load command 11
          cmd LC_LOAD_DYLIB
      cmdsize 88
         name @@HOMEBREW_PREFIX@@/opt/onig/lib/libonig.5.dylib (offset 24)
Load command 12
          cmd LC_LOAD_DYLIB
      cmdsize 56
         name /usr/lib/libSystem.B.dylib (offset 24)
Load command 13
          cmd LC_RPATH
      cmdsize 48
         path @@HOMEBREW_PREFIX@@/lib (offset 12)
Load command 14
          cmd LC_LOAD_DYLIB
      cmdsize 88
         name @@HOMEBREW_PREFIX@@/opt/onig/lib/libonig.5.dylib (offset 24)
";
        let args: Vec<String> =
            install_name_args(load_commands, &replacements(Path::new("/p"), &[]))
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect();
        assert_eq!(
            args,
            [
                "-id",
                "/p/opt/foo/lib/libfoo.1.dylib",
                "-change",
                "@@HOMEBREW_PREFIX@@/opt/onig/lib/libonig.5.dylib",
                "/p/opt/onig/lib/libonig.5.dylib",
                "-rpath",
                "@@HOMEBREW_PREFIX@@/lib",
                "/p/lib",
            ]
        );
    }
}
