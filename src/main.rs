use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{Cursor, ErrorKind, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

mod relocate;

const MACOS_RELEASES: [(u32, &str); 6] = [
    (26, "tahoe"),
    (15, "sequoia"),
    (14, "sonoma"),
    (13, "ventura"),
    (12, "monterey"),
    (11, "big_sur"),
];

#[derive(Clone, Copy)]
struct Platform {
    mac: bool,
    arm: bool,
    macos_major: u32,
}

#[derive(Debug, PartialEq)]
struct Artifact {
    url: String,
    sha256: String,
    ghcr: bool,
    deps: Vec<String>,
    cellar: Option<Cellar>,
}

#[derive(Debug, PartialEq, Clone)]
enum Cellar {
    Any,
    SkipRelocation,
    Fixed(String),
}

impl Cellar {
    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            ":any" => Cellar::Any,
            ":any_skip_relocation" => Cellar::SkipRelocation,
            path if path.starts_with('/') => Cellar::Fixed(path.to_string()),
            other => bail!("unknown bottle cellar {other}"),
        })
    }
}

fn main() -> Result<()> {
    let specs: Vec<String> = env::args().skip(1).collect();
    if specs.is_empty() {
        eprintln!("usage: tapget <formula | user/tap/formula>...");
        std::process::exit(2);
    }
    let home = PathBuf::from(env::var("HOME")?);
    let platform = Platform::current()?;
    for spec in &specs {
        install(spec, platform, &home).with_context(|| format!("installing {spec}"))?;
    }
    Ok(())
}

impl Platform {
    fn current() -> Result<Self> {
        let mac = cfg!(target_os = "macos");
        let macos_major = if mac {
            let out = Command::new("sw_vers").arg("-productVersion").output()?;
            String::from_utf8(out.stdout)?
                .trim()
                .split('.')
                .next()
                .unwrap_or_default()
                .parse()
                .context("parsing macOS version")?
        } else {
            0
        };
        Ok(Platform {
            mac,
            arm: cfg!(target_arch = "aarch64"),
            macos_major,
        })
    }

    fn bottle_tags(self) -> Vec<String> {
        let mut tags: Vec<String> = if self.mac {
            let prefix = if self.arm { "arm64_" } else { "" };
            MACOS_RELEASES
                .iter()
                .filter(|(major, _)| *major <= self.macos_major)
                .map(|(_, name)| format!("{prefix}{name}"))
                .collect()
        } else {
            vec![
                if self.arm {
                    "arm64_linux"
                } else {
                    "x86_64_linux"
                }
                .to_string(),
            ]
        };
        tags.push("all".to_string());
        tags
    }

    fn default_cellar(self) -> String {
        match (self.mac, self.arm) {
            (true, true) => "/opt/homebrew/Cellar",
            (true, false) => "/usr/local/Cellar",
            (false, _) => "/home/linuxbrew/.linuxbrew/Cellar",
        }
        .to_string()
    }
}

fn install(spec: &str, platform: Platform, home: &Path) -> Result<()> {
    let (name, artifact) = resolve(spec, platform)?;
    let bin_dir = home.join(".local/bin");
    let Some(cellar) = &artifact.cellar else {
        return install_release(&name, &artifact, &bin_dir);
    };
    let prefix = home.join(".local/tapget");
    install_deps(&name, &artifact.deps, platform, &prefix)?;
    install_keg(&name, &artifact, cellar, &prefix)?;
    link_bins(&prefix.join("opt").join(&name), &bin_dir)
}

fn resolve(spec: &str, platform: Platform) -> Result<(String, Artifact)> {
    match spec.split('/').collect::<Vec<_>>()[..] {
        [name] => Ok((name.to_string(), core_artifact(name, platform)?)),
        [user, tap, name] => Ok((name.to_string(), tap_artifact(user, tap, name, platform)?)),
        _ => bail!("expected <formula> or <user>/<tap>/<formula>, got {spec}"),
    }
}

fn fetch(name: &str, artifact: &Artifact, dir: &Path) -> Result<()> {
    let bytes = download(artifact)?;
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if digest != artifact.sha256 {
        bail!(
            "sha256 mismatch for {}: expected {}, got {digest}",
            artifact.url,
            artifact.sha256
        );
    }
    fs::create_dir_all(dir)?;
    unpack(&bytes, dir, name)
}

fn install_release(name: &str, artifact: &Artifact, bin_dir: &Path) -> Result<()> {
    let work = tempfile::tempdir()?;
    fetch(name, artifact, work.path())?;
    let bins = find_binaries(work.path())?;
    if bins.is_empty() {
        bail!("no executables found in {}", artifact.url);
    }
    fs::create_dir_all(bin_dir)?;
    for src in bins {
        let file_name = src.file_name().context("binary has no file name")?;
        place_bin(bin_dir, file_name, |staging| {
            fs::copy(&src, staging)?;
            fs::set_permissions(staging, fs::Permissions::from_mode(0o755))?;
            Ok(())
        })?;
    }
    Ok(())
}

fn place_bin(
    bin_dir: &Path,
    file_name: &OsStr,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let target = bin_dir.join(file_name);
    let staging = bin_dir.join(format!(".{}.tapget", file_name.to_string_lossy()));
    match fs::remove_file(&staging) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    write(&staging)?;
    fs::rename(&staging, &target)?;
    println!("installed {}", target.display());
    Ok(())
}

fn install_deps(name: &str, deps: &[String], platform: Platform, prefix: &Path) -> Result<()> {
    let mut seen = HashSet::from([name.to_string()]);
    let mut todo = deps.to_vec();
    while let Some(spec) = todo.pop() {
        if !seen.insert(spec.clone()) {
            continue;
        }
        let (dep, artifact) = resolve(&spec, platform)?;
        let cellar = artifact
            .cellar
            .clone()
            .with_context(|| format!("dependency {dep} has no bottle"))?;
        let opt = prefix.join("opt").join(&dep);
        if matches!(cellar, Cellar::Fixed(_))
            && let Some((command, args)) = interpreter(&dep)
        {
            if fs::read_link(&opt).is_ok() && opt.exists() {
                println!("using the {dep} that tapget installed");
                continue;
            }
            if let Some(path) = system_executable(&command, args, prefix) {
                println!("using {} for dependency {dep}", path.display());
                reset_opt(&opt)?;
                fs::create_dir_all(opt.join("bin"))?;
                symlink(&path, opt.join("bin").join(command))?;
                continue;
            }
            println!("no usable {command} on PATH, so tapget installs the {dep} bottle");
        }
        println!("installing dependency {dep}");
        install_keg(&dep, &artifact, &cellar, prefix)?;
        todo.extend(artifact.deps);
    }
    Ok(())
}

fn interpreter(formula: &str) -> Option<(String, [&'static str; 2])> {
    if formula == "node" {
        return Some(("node".to_string(), ["-p", "process.execPath"]));
    }
    let version = formula.strip_prefix("python@")?;
    Some((
        format!("python{version}"),
        ["-c", "import sys; print(sys.executable)"],
    ))
}

fn system_executable(command: &str, args: [&str; 2], prefix: &Path) -> Option<PathBuf> {
    let out = Command::new(command).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    let prefix = fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    (!fs::canonicalize(&path).ok()?.starts_with(prefix)).then_some(path)
}

fn install_keg(name: &str, artifact: &Artifact, cellar: &Cellar, prefix: &Path) -> Result<()> {
    let formula_dir = prefix.join("Cellar").join(name);
    fs::create_dir_all(&formula_dir)?;
    let stage = tempfile::tempdir_in(prefix)?;
    fetch(name, artifact, stage.path())?;
    let mut unpacked = fs::read_dir(stage.path().join(name))
        .with_context(|| format!("bottle for {name} has no {name} folder"))?;
    let (Some(entry), None) = (unpacked.next(), unpacked.next()) else {
        bail!("bottle for {name} must have exactly one version folder");
    };
    let entry = entry?;
    let unrelocated = relocate::relocate_keg(&entry.path(), prefix, &artifact.deps)?;
    if let Cellar::Fixed(old) = cellar {
        eprintln!(
            "warning: the {name} bottle is built for {old}; paths compiled into its binaries still point there"
        );
    }
    if unrelocated > 0 {
        eprintln!("warning: {unrelocated} files in {name} still contain Homebrew placeholders");
    }
    let keg = formula_dir.join(entry.file_name());
    if keg.exists() {
        fs::remove_dir_all(&keg)?;
    }
    fs::rename(entry.path(), &keg)?;
    let opt = prefix.join("opt").join(name);
    reset_opt(&opt)?;
    symlink(
        Path::new("../Cellar").join(name).join(entry.file_name()),
        opt,
    )?;
    Ok(())
}

fn reset_opt(opt: &Path) -> Result<()> {
    match fs::symlink_metadata(opt) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(opt)?,
        Ok(_) => fs::remove_file(opt)?,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(opt.parent().context("opt has no parent")?)?
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn link_bins(opt: &Path, bin_dir: &Path) -> Result<()> {
    fs::create_dir_all(bin_dir)?;
    let mut linked = 0;
    for dir in ["bin", "sbin"] {
        let entries = match fs::read_dir(opt.join(dir)) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let file_name = entry?.file_name();
            place_bin(bin_dir, &file_name, |staging| {
                Ok(symlink(opt.join(dir).join(&file_name), staging)?)
            })?;
            linked += 1;
        }
    }
    if linked == 0 {
        bail!("{} has no executables in bin or sbin", opt.display());
    }
    Ok(())
}

fn run<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(program: &str, args: I) -> Result<String> {
    let out = Command::new(program).args(args).output()?;
    if !out.status.success() {
        bail!("{program} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn core_artifact(name: &str, platform: Platform) -> Result<Artifact> {
    let json: Value = ureq::get(&format!("https://formulae.brew.sh/api/formula/{name}.json"))
        .call()?
        .into_json()?;
    let files = json["bottle"]["stable"]["files"]
        .as_object()
        .context("formula has no bottles")?;
    let tag = platform
        .bottle_tags()
        .into_iter()
        .find(|tag| files.contains_key(tag))
        .with_context(|| format!("no bottle for this platform, available: {:?}", files.keys()))?;
    let file = &files[&tag];
    Ok(Artifact {
        url: file["url"]
            .as_str()
            .context("bottle has no url")?
            .to_string(),
        sha256: file["sha256"]
            .as_str()
            .context("bottle has no sha256")?
            .to_string(),
        ghcr: true,
        deps: json["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d.as_str().map(String::from))
            .collect(),
        cellar: Some(Cellar::parse(
            file["cellar"].as_str().context("bottle has no cellar")?,
        )?),
    })
}

fn tap_artifact(user: &str, tap: &str, name: &str, platform: Platform) -> Result<Artifact> {
    let base = format!("https://raw.githubusercontent.com/{user}/homebrew-{tap}/HEAD");
    for path in [
        format!("Formula/{name}.rb"),
        format!("Casks/{name}.rb"),
        format!("HomebrewFormula/{name}.rb"),
        format!("{name}.rb"),
    ] {
        match ureq::get(&format!("{base}/{path}")).call() {
            Ok(resp) => return parse_formula(&resp.into_string()?, name, platform),
            Err(ureq::Error::Status(404, _)) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    bail!("{name} not found in {user}/homebrew-{tap}")
}

#[derive(Clone, Copy, PartialEq)]
enum Frame {
    Neutral,
    Cond(bool),
    Os(bool),
    Arch(bool),
    Bottle,
}

fn parse_formula(source: &str, name: &str, platform: Platform) -> Result<Artifact> {
    let mut stack: Vec<Frame> = Vec::new();
    let mut version = None;
    let mut root_url = None;
    let mut bottles: HashMap<String, (String, Cellar)> = HashMap::new();
    let mut url: Option<String> = None;
    let mut sha256: Option<String> = None;
    let mut deps = Vec::new();

    let condition = |expr: &str| -> Frame {
        if expr.contains("Hardware::CPU.arm?") {
            Frame::Arch(platform.arm)
        } else if expr.contains("Hardware::CPU.intel?") {
            Frame::Arch(!platform.arm)
        } else if expr.contains("OS.mac?") {
            Frame::Os(platform.mac)
        } else if expr.contains("OS.linux?") {
            Frame::Os(!platform.mac)
        } else {
            Frame::Neutral
        }
    };

    for line in source.lines().map(str::trim) {
        let word = line.split_whitespace().next().unwrap_or_default();
        let active = stack.iter().all(|f| {
            matches!(
                f,
                Frame::Neutral | Frame::Os(true) | Frame::Arch(true) | Frame::Cond(true)
            )
        });
        match word {
            "end" => {
                stack.pop();
            }
            "else" => {
                if let Some(top) = stack.last_mut() {
                    *top = match *top {
                        Frame::Os(m) => Frame::Os(!m),
                        Frame::Arch(m) => Frame::Arch(!m),
                        _ => Frame::Neutral,
                    };
                }
            }
            "elsif" => {
                if let Some(top) = stack.last_mut() {
                    *top = condition(line);
                }
            }
            "if" | "unless" => {
                let frame = condition(line);
                stack.push(if word == "unless" {
                    match frame {
                        Frame::Os(m) => Frame::Os(!m),
                        Frame::Arch(m) => Frame::Arch(!m),
                        f => f,
                    }
                } else {
                    frame
                });
            }
            "on_macos" => stack.push(Frame::Os(platform.mac)),
            "on_linux" => stack.push(Frame::Os(!platform.mac)),
            "on_arm" => stack.push(Frame::Arch(platform.arm)),
            "on_intel" => stack.push(Frame::Arch(!platform.arm)),
            "bottle" if line.ends_with(" do") => stack.push(Frame::Bottle),
            "resource" | "patch" | "head" | "test" | "livecheck" if line.ends_with(" do") => {
                stack.push(Frame::Cond(false))
            }
            "version" if stack.len() <= 1 => version = quoted(line),
            "root_url" if stack.last() == Some(&Frame::Bottle) => root_url = quoted(line),
            "sha256" if stack.last() == Some(&Frame::Bottle) => {
                if let Some((tag, sha)) = bottle_sha(line) {
                    bottles.insert(tag, (sha, bottle_cellar(line, platform)?));
                }
            }
            "depends_on" if active && !line.contains("=>") => deps.extend(quoted(line)),
            "url" if active && url.is_none() => url = quoted(line),
            "sha256" if active && sha256.is_none() => sha256 = quoted(line),
            "case" | "begin" | "def" | "class" | "module" | "while" | "until" => {
                stack.push(Frame::Neutral)
            }
            _ if line.ends_with(" do") || (line.contains(" do |") && !line.ends_with(" end")) => {
                stack.push(Frame::Neutral)
            }
            _ => {}
        }
    }

    if let Some((tag, (sha256, cellar))) = platform
        .bottle_tags()
        .into_iter()
        .find_map(|t| bottles.remove(&t).map(|b| (t, b)))
    {
        let root = root_url.unwrap_or_else(|| "https://ghcr.io/v2/homebrew/core".to_string());
        let ghcr = root.starts_with("https://ghcr.io/v2/");
        let url = if ghcr {
            format!("{root}/{}/blobs/sha256:{sha256}", name.replace('@', "/"))
        } else {
            let version = version.context("bottle formula has no explicit version")?;
            format!("{root}/{name}-{version}.{tag}.bottle.tar.gz")
        };
        return Ok(Artifact {
            url,
            sha256,
            ghcr,
            deps,
            cellar: Some(cellar),
        });
    }

    let (Some(url), Some(sha256)) = (url, sha256) else {
        bail!("no url and sha256 for this platform");
    };
    let url = match &version {
        Some(v) => url.replace("#{version}", v),
        None => url,
    };
    if url.contains("#{") {
        bail!("cannot resolve interpolation in {url}");
    }
    Ok(Artifact {
        url,
        sha256,
        ghcr: false,
        deps,
        cellar: None,
    })
}

fn quoted(line: &str) -> Option<String> {
    let start = line.find('"')? + 1;
    let len = line[start..].find('"')?;
    Some(line[start..start + len].to_string())
}

fn bottle_cellar(line: &str, platform: Platform) -> Result<Cellar> {
    let Some((_, rest)) = line.split_once("cellar: ") else {
        return Ok(Cellar::Fixed(platform.default_cellar()));
    };
    match quoted(rest) {
        Some(path) if rest.starts_with('"') => Cellar::parse(&path),
        _ => Cellar::parse(rest.split(',').next().unwrap_or_default().trim()),
    }
}

fn bottle_sha(line: &str) -> Option<(String, String)> {
    let idx = line.rfind(": \"")?;
    let tag = line[..idx].rsplit([' ', ',']).next()?.to_string();
    Some((tag, quoted(&line[idx..])?))
}

fn download(artifact: &Artifact) -> Result<Vec<u8>> {
    let mut req = ureq::get(&artifact.url);
    if artifact.ghcr {
        req = req.set("Authorization", "Bearer QQ==");
    }
    let mut bytes = Vec::new();
    req.call()?.into_reader().read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn unpack(bytes: &[u8], dir: &Path, name: &str) -> Result<()> {
    match bytes {
        [0x1f, 0x8b, ..] => tar::Archive::new(GzDecoder::new(bytes)).unpack(dir)?,
        [b'P', b'K', 3, 4, ..] => zip::ZipArchive::new(Cursor::new(bytes))?.extract(dir)?,
        [0xcf, 0xfa, 0xed, 0xfe, ..]
        | [0xca, 0xfe, 0xba, 0xbe, ..]
        | [0x7f, b'E', b'L', b'F', ..]
        | [b'#', b'!', ..] => {
            let path = dir.join(name);
            fs::write(&path, bytes)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
        _ => bail!("unsupported archive format"),
    }
    Ok(())
}

fn walk(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                todo.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn find_binaries(dir: &Path) -> Result<Vec<PathBuf>> {
    let all: Vec<PathBuf> = walk(dir)?
        .into_iter()
        .filter(|p| {
            fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .collect();
    let in_bin: Vec<PathBuf> = all
        .iter()
        .filter(|p| {
            p.parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "bin")
        })
        .cloned()
        .collect();
    Ok(if in_bin.is_empty() { all } else { in_bin })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARM_MAC: Platform = Platform {
        mac: true,
        arm: true,
        macos_major: 15,
    };
    const INTEL_LINUX: Platform = Platform {
        mac: false,
        arm: false,
        macos_major: 0,
    };

    const GORELEASER: &str = r#"
class Foo < Formula
  desc "foo"
  version "1.2.3"

  on_macos do
    if Hardware::CPU.intel?
      url "https://example.com/v#{version}/foo_Darwin_x86_64.tar.gz"
      sha256 "mac-intel"
      def install
        bin.install "foo"
      end
    end
    if Hardware::CPU.arm?
      url "https://example.com/v#{version}/foo_Darwin_arm64.tar.gz"
      sha256 "mac-arm"
    end
  end

  on_linux do
    if Hardware::CPU.intel? && Hardware::CPU.is_64_bit?
      url "https://example.com/v#{version}/foo_Linux_x86_64.tar.gz"
      sha256 "linux-intel"
    end
  end
end
"#;

    const BOTTLED: &str = r#"
class Bar < Formula
  url "https://example.com/bar-2.0.tar.gz"
  sha256 "source"

  depends_on "pkgconf" => :build
  depends_on "pcre2"

  bottle do
    root_url "https://ghcr.io/v2/someone/tap"
    sha256 cellar: :any_skip_relocation, arm64_tahoe: "tahoe-sha"
    sha256 cellar: :any_skip_relocation, arm64_sonoma: "sonoma-sha"
    sha256 cellar: :any_skip_relocation, x86_64_linux: "linux-sha"
  end

  resource "extra" do
    url "https://example.com/extra.tar.gz"
    sha256 "extra"
  end
end
"#;

    const CASK: &str = r#"
cask "baz" do
  version "3.1"

  on_macos do
    on_arm do
      sha256 "cask-arm"
      url "https://example.com/v#{version}/baz_Darwin_arm64.tar.gz"
    end
    on_intel do
      sha256 "cask-intel"
      url "https://example.com/v#{version}/baz_Darwin_x86_64.tar.gz"
    end
  end

  livecheck do
    skip "Auto-generated on release."
  end
  binary "baz"
end
"#;

    #[test]
    fn picks_cask_release_with_sha_before_url() {
        let cask = parse_formula(CASK, "baz", ARM_MAC).unwrap();
        assert_eq!(cask.url, "https://example.com/v3.1/baz_Darwin_arm64.tar.gz");
        assert_eq!(cask.sha256, "cask-arm");
    }

    #[test]
    fn picks_release_for_platform() {
        let arm = parse_formula(GORELEASER, "foo", ARM_MAC).unwrap();
        assert_eq!(
            arm.url,
            "https://example.com/v1.2.3/foo_Darwin_arm64.tar.gz"
        );
        assert_eq!(arm.sha256, "mac-arm");
        let linux = parse_formula(GORELEASER, "foo", INTEL_LINUX).unwrap();
        assert_eq!(linux.sha256, "linux-intel");
    }

    #[test]
    fn picks_newest_bottle_not_newer_than_os() {
        let bottle = parse_formula(BOTTLED, "bar", ARM_MAC).unwrap();
        assert_eq!(
            bottle,
            Artifact {
                url: "https://ghcr.io/v2/someone/tap/bar/blobs/sha256:sonoma-sha".to_string(),
                sha256: "sonoma-sha".to_string(),
                ghcr: true,
                deps: vec!["pcre2".to_string()],
                cellar: Some(Cellar::SkipRelocation),
            }
        );
        assert_eq!(
            parse_formula(BOTTLED, "bar", INTEL_LINUX).unwrap().sha256,
            "linux-sha"
        );
    }

    #[test]
    fn reads_bottle_cellar_with_platform_default() {
        let formula = r#"
class Qux < Formula
  bottle do
    root_url "https://ghcr.io/v2/someone/tap"
    sha256 arm64_sequoia: "sequoia-sha"
    sha256 cellar: :any, arm64_sonoma: "sonoma-sha"
    sha256 cellar: "/home/linuxbrew/.linuxbrew/Cellar", x86_64_linux: "linux-sha"
  end
end
"#;
        assert_eq!(
            parse_formula(formula, "qux", ARM_MAC).unwrap().cellar,
            Some(Cellar::Fixed("/opt/homebrew/Cellar".to_string()))
        );
        let sonoma = Platform {
            macos_major: 14,
            ..ARM_MAC
        };
        assert_eq!(
            parse_formula(formula, "qux", sonoma).unwrap().cellar,
            Some(Cellar::Any)
        );
        assert_eq!(
            parse_formula(formula, "qux", INTEL_LINUX).unwrap().cellar,
            Some(Cellar::Fixed(
                "/home/linuxbrew/.linuxbrew/Cellar".to_string()
            ))
        );
    }
}
