//! `cargo plugin`: makes the one file that users drop into the client.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::IgnoredAny;
use sha2::{Digest, Sha256};
use sleep_plugin::PLUGIN_FILE;
use sleep_plugin_package::{COMMON, EXTENSION, Manifest, Package, extract, pack, platform};
use zip::ZipArchive;

const USAGE: &str = "\
cargo plugin build [NAME|FOLDER]...  build plugins, by default all in plugins/ for this system
cargo plugin merge FILE...           join builds of a plugin for different systems into one file

The result is dist/NAME.sleepplugin.";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, rest) = args.split_first().map_or(("", &[][..]), |(c, rest)| (c.as_str(), rest));
    match (command, rest) {
        ("build", []) => build_all(),
        ("build", names) => names.iter().try_for_each(|name| {
            let source = Source::read(&folder_of(name))?;
            ensure!(source.fits(), "{name} не собирается для {}, только для {:?}", platform(), source.meta.platforms);
            let missing = source.missing_tools();
            ensure!(missing.is_empty(), "{name}: для сборки нужны {}", missing.join(", "));
            source.build()
        }),
        ("merge", files @ [_, _, ..]) => merge(files),
        _ => bail!("{USAGE}"),
    }
}

/// A plugin of this repository by name, any other by its folder.
fn folder_of(name: &str) -> PathBuf {
    let own = Path::new("plugins").join(name);
    if own.join("Cargo.toml").is_file() { own } else { name.into() }
}

fn build_all() -> Result<()> {
    let mut folders: Vec<_> = fs::read_dir("plugins")
        .context("нет папки plugins: запустите из корня репозитория или укажите папку плагина")?
        .filter_map(|e| Some(e.ok()?.path()))
        // Without that it is a part of the client, like `devices`.
        .filter(|p| fs::read_to_string(p.join("Cargo.toml")).is_ok_and(|s| s.contains("[package.metadata.sleep]")))
        .collect();
    folders.sort();
    for folder in folders {
        let source = Source::read(&folder)?;
        if !source.fits() {
            continue;
        }
        let missing = source.missing_tools();
        if !missing.is_empty() {
            eprintln!("Пропускаю {}: для сборки нужны {}", source.manifest.id, missing.join(", "));
            continue;
        }
        source.build()?;
    }
    Ok(())
}

fn pack_folder(folder: &Path, dist: &Path) -> Result<()> {
    let file = dist.join(Manifest::read(folder)?.id).with_extension(EXTENSION);
    pack(folder, &file)?;
    println!("{}", file.display());
    Ok(())
}

fn merge(files: &[String]) -> Result<()> {
    let folder = Path::new("target/plugins/.merge");
    clear(folder)?;
    let mut first: Option<Manifest> = None;
    for file in files {
        let mut package = Package::open(Path::new(file)).with_context(|| file.clone())?;
        let first = first.get_or_insert_with(|| package.manifest.clone());
        ensure!(*first == package.manifest, "{file}: другой плагин или другая версия");
        package.unpack_all(folder)?;
    }
    pack_folder(folder, Path::new("dist"))
}

fn clear(folder: &Path) -> Result<()> {
    if folder.exists() {
        fs::remove_dir_all(folder)?;
    }
    Ok(fs::create_dir_all(folder)?)
}

/// `[package.metadata.sleep]` in a plugin's Cargo.toml.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    name: String,
    #[serde(default)]
    about: String,
    /// `macos` or `macos-aarch64`; empty for all.
    #[serde(default)]
    platforms: Vec<String>,
    /// Cargo features to enable when compiling this plugin.
    #[serde(default)]
    features: Vec<String>,
    /// External tools needed on `PATH`; skipped in `build` all when absent.
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    files: Vec<Download>,
}

/// A file from the internet that the plugin needs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Download {
    /// `macos-aarch64`; without it the file is for every platform.
    platform: Option<String>,
    url: String,
    sha256: String,
    /// Where to put it in the plugin's folder.
    to: Option<PathBuf>,
    /// Or, for a zip archive, which of its folders to put where.
    #[serde(default)]
    unzip: BTreeMap<PathBuf, PathBuf>,
    /// Paths in the archive to leave out.
    #[serde(default)]
    skip: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<CargoPackage>,
    target_directory: PathBuf,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    sleep: Option<Meta>,
    #[serde(flatten)]
    _other: BTreeMap<String, IgnoredAny>,
}

/// A line of `cargo build --message-format=json`.
#[derive(Deserialize)]
struct Message {
    reason: String,
    package_id: Option<String>,
    #[serde(default)]
    filenames: Vec<PathBuf>,
}

/// The source of a plugin.
struct Source {
    cargo_toml: PathBuf,
    package_id: String,
    manifest: Manifest,
    meta: Meta,
    target: PathBuf,
    dist: PathBuf,
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn has_tool(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| {
        let bin = dir.join(name);
        bin.is_file() || (cfg!(windows) && bin.with_extension("exe").is_file())
    })
}

impl Source {
    fn read(folder: &Path) -> Result<Self> {
        let cargo_toml = folder.join("Cargo.toml");
        ensure!(cargo_toml.is_file(), "нет такого плагина: {}", folder.display());
        let output = cargo()
            .args(["metadata", "--no-deps", "--format-version=1", "--manifest-path"])
            .arg(&cargo_toml)
            .stderr(Stdio::inherit())
            .output()?;
        ensure!(output.status.success(), "cargo metadata: {}", output.status);
        let workspace: Workspace = serde_json::from_slice(&output.stdout)?;
        let wanted = cargo_toml.canonicalize()?;
        let package = workspace
            .packages
            .into_iter()
            .find(|p| p.manifest_path.canonicalize().is_ok_and(|p| p == wanted))
            .context("cargo не нашёл пакет")?;
        let meta = package
            .metadata
            .and_then(|m| m.sleep)
            .with_context(|| format!("в {} нет [package.metadata.sleep]", cargo_toml.display()))?;
        let manifest = Manifest {
            id: package.name.strip_prefix("sleep-plugin-").unwrap_or(&package.name).to_owned(),
            name: meta.name.clone(),
            version: package.version,
            about: meta.about.clone(),
        };
        Ok(Self {
            cargo_toml,
            package_id: package.id,
            manifest,
            meta,
            target: workspace.target_directory.join("plugins"),
            dist: workspace.workspace_root.join("dist"),
        })
    }

    fn fits(&self) -> bool {
        let platforms = &self.meta.platforms;
        platforms.is_empty() || platforms.iter().any(|p| *p == platform() || p == std::env::consts::OS)
    }

    fn missing_tools(&self) -> Vec<&str> {
        self.meta.requires.iter().map(String::as_str).filter(|t| !has_tool(t)).collect()
    }

    fn build(&self) -> Result<()> {
        let id = &self.manifest.id;
        let library = self.compile().with_context(|| id.clone())?;
        let folder = self.target.join(".build").join(id);
        clear(&folder)?;
        self.manifest.write(&folder)?;
        let own = folder.join(platform());
        fs::create_dir_all(&own)?;
        fs::copy(library, own.join(PLUGIN_FILE))?;
        for file in self.meta.files.iter().filter(|f| f.platform.as_ref().is_none_or(|p| *p == platform())) {
            let place = if file.platform.is_some() { own.clone() } else { folder.join(COMMON) };
            file.put(&self.target.join(".downloads"), &place).with_context(|| file.url.clone())?;
        }
        pack_folder(&folder, &self.dist)?;
        // As the client will install it: checks the package, and serves the
        // examples and tests that want a plugin's folder.
        let installed = self.target.join(id);
        clear(&installed)?;
        Package::open(&self.dist.join(id).with_extension(EXTENSION))?.unpack(&installed)
    }

    /// Returns the path of the library.
    fn compile(&self) -> Result<PathBuf> {
        // Plugins that are tested from outside are an `rlib` as well. Nobody needs that here,
        // and it would do without link-time optimisation.
        let mut cmd = cargo();
        cmd.args(["rustc", "--lib", "--crate-type=cdylib", "--release"]);
        if !self.meta.features.is_empty() {
            cmd.args(["--features", &self.meta.features.join(",")]);
        }
        let output = cmd
            .args(["--message-format=json-render-diagnostics", "--manifest-path"])
            .arg(&self.cargo_toml)
            .stderr(Stdio::inherit())
            .output()?;
        ensure!(output.status.success(), "не собрался");
        let mut library = None;
        for line in output.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let message: Message = serde_json::from_slice(line)?;
            if message.reason == "compiler-artifact" && message.package_id.as_ref() == Some(&self.package_id) {
                let extension = |p: &PathBuf| p.extension().is_some_and(|e| e == std::env::consts::DLL_EXTENSION);
                library = message.filenames.into_iter().find(extension).or(library);
            }
        }
        library.context("cargo не сообщил, где библиотека")
    }
}

impl Download {
    fn put(&self, cache: &Path, folder: &Path) -> Result<()> {
        ensure!(self.to.is_some() != !self.unzip.is_empty(), "нужно либо to, либо unzip");
        let file = self.fetch(cache)?;
        if let Some(to) = &self.to {
            let to = folder.join(to);
            fs::create_dir_all(to.parent().context("no parent folder")?)?;
            fs::copy(file, to)?;
            return Ok(());
        }
        extract(&mut ZipArchive::new(File::open(file)?)?, folder, |path| {
            if self.skip.iter().any(|s| path.starts_with(s)) {
                return None;
            }
            self.unzip.iter().find_map(|(from, to)| Some(to.join(path.strip_prefix(from).ok()?)))
        })
    }

    /// Downloads the file unless it is there already.
    fn fetch(&self, cache: &Path) -> Result<PathBuf> {
        let file = cache.join(&self.sha256);
        if file.is_file() {
            return Ok(file);
        }
        fs::create_dir_all(cache)?;
        let part = file.with_extension("part");
        eprintln!("Скачиваю {}", self.url);
        // curl comes with macOS and Windows, and is common on Linux.
        let status = Command::new("curl").args(["-fL", "--progress-bar", "-o"]).arg(&part).arg(&self.url).status();
        ensure!(status.context("нужен curl")?.success(), "не скачалось");
        let mut hash = Sha256::new();
        std::io::copy(&mut File::open(&part)?, &mut hash)?;
        let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(sum == self.sha256, "контрольная сумма не та: {sum}");
        fs::rename(&part, &file)?;
        Ok(file)
    }
}
