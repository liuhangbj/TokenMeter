//! Isolated data and opt-in evidence for the domestic WorkBuddy desktop QA build.

use super::workbuddy::{
    credits::qa_sample::{self, EvidenceError, Receipt, Rejection, MAX_SAMPLE_BYTES},
    Readout,
};
use anyhow::{anyhow, bail, Result};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

pub(crate) const SYNTHETIC: bool = cfg!(feature = "workbuddy-desktop-qa-synthetic");
pub(crate) const IDENTIFIER: &str = if SYNTHETIC {
    "com.hangbits.tokenmeter.qa.wbdesktop.observe.obfix.797vlm.synthetic"
} else {
    "com.hangbits.tokenmeter.qa.wbdesktop.ac10shape.8lehru.live"
};
pub(crate) const PRODUCT: &str = if SYNTHETIC {
    "TokenMeter WB Desktop Fixture Observe Fix 797vLm"
} else {
    "TokenMeter WB Desktop QA AC10 Shape 8Lehru"
};
const SAMPLE: &str = "workbuddy-cn-personal-summary.json";

#[cfg(feature = "workbuddy-desktop-qa-synthetic")]
#[path = "desktop_qa_scene.rs"]
pub(crate) mod scene;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PanelMode {
    #[default]
    Normal,
    Stable,
    Observe,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    panel: PanelMode,
    capture_sample: bool,
    #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
    scene: Option<scene::Scene>,
}

struct Config {
    directory: PathBuf,
    _directory_lock: File,
    options: Options,
}

static CONFIG: OnceLock<Config> = OnceLock::new();
static PANEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static RENEWAL_ATTEMPTED: AtomicBool = AtomicBool::new(false);
static SAMPLE_WRITTEN: AtomicBool = AtomicBool::new(false);

fn flags(args: impl IntoIterator<Item = String>) -> Result<Options> {
    let mut args = args.into_iter();
    if args.next().as_deref() != Some("--workbuddy-desktop-qa") {
        bail!("必须通过 WorkBuddy 桌面 QA 启动入口启动");
    }
    let mut options = Options::default();
    for arg in args {
        match arg.as_str() {
            "--qa-show-panel" if options.panel == PanelMode::Normal => {
                options.panel = PanelMode::Stable
            }
            "--qa-observe-panel" if options.panel == PanelMode::Normal => {
                options.panel = PanelMode::Observe
            }
            "--qa-capture-sample" if !options.capture_sample => options.capture_sample = true,
            #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
            value if options.scene.is_none() && value.starts_with("--qa-fixture=") => {
                options.scene = scene::Scene::parse(value);
                if options.scene.is_none() {
                    bail!("无效的 WorkBuddy 桌面 QA 合成场景");
                }
            }
            _ => bail!("无效的 WorkBuddy 桌面 QA 启动参数"),
        }
    }
    #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
    if options.scene.is_some() && options.capture_sample {
        bail!("固定合成场景不使用采样入口");
    }
    Ok(options)
}

/// Require the packaged binary in a private task root. The data path can neither
/// come from IPC/argv/env nor fall back to the regular app's home directory.
fn task_root(exe: &Path) -> Result<&Path> {
    let root = exe
        .ancestors()
        .nth(5)
        .ok_or_else(|| anyhow!("无效的 WorkBuddy 桌面 QA 安装位置"))?;
    let expected = root
        .join("artifacts")
        .join(format!("{PRODUCT}.app"))
        .join("Contents/MacOS/tokenmeter");
    if exe != expected
        || root.parent() != Some(Path::new("/private/tmp"))
        || !root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("tokenmeter-wb-desktop."))
        || exe.canonicalize()? != exe
    {
        bail!("无效的 WorkBuddy 桌面 QA 安装位置");
    }
    Ok(root)
}

fn validate_directory(path: &Path, owner: u32) -> Result<()> {
    let directory = fs::symlink_metadata(path)?;
    if !directory.is_dir() || directory.mode() & 0o7777 != 0o700 || directory.uid() != owner {
        bail!("WorkBuddy 桌面 QA 要求属主独占目录（0700）");
    }
    Ok(())
}

fn lock_directory(path: &Path, owner: u32) -> Result<File> {
    validate_directory(path, owner)?;
    // Lock the directory inode itself. No socket setup or lock-file removal can
    // open a second writer, and macOS releases the lock even on SIGKILL.
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    match directory.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("WorkBuddy 桌面 QA 已有实例；请先退出该实例"),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    let locked = directory.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if !named.is_dir()
        || named.mode() & 0o7777 != 0o700
        || named.uid() != owner
        || (named.dev(), named.ino()) != (locked.dev(), locked.ino())
    {
        bail!("WorkBuddy 桌面 QA 数据目录发生变化");
    }
    Ok(directory)
}

fn validate_contents(directory: &Path, owner: u32, settings_only: bool) -> Result<()> {
    validate_directory(directory, owner)?;
    let mut key = false;
    let mut credentials = false;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file = fs::symlink_metadata(entry.path())?;
        if !file.is_file()
            || file.mode() & 0o7777 != 0o600
            || file.uid() != owner
            || file.nlink() != 1
        {
            bail!("WorkBuddy 桌面 QA 目录包含非私有文件");
        }
        match entry.file_name().to_str() {
            Some("credentials.key") if !settings_only && file.len() == 32 => key = true,
            Some("credentials.json") if !settings_only => credentials = true,
            Some(SAMPLE) if !settings_only => {}
            Some("settings.json") => {}
            // A crash may leave an uncommitted private temporary file from
            // the atomic writer. It is never read as settings, key or sample.
            Some(name)
                if name
                    .strip_prefix(".tokenmeter-write-")
                    .is_some_and(|suffix| {
                        suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    }) => {}
            _ => bail!("WorkBuddy 桌面 QA 目录包含未获准的文件"),
        }
    }
    if credentials && !key {
        bail!("WorkBuddy 桌面 QA 缺少配套的加密主密钥");
    }
    Ok(())
}

pub(crate) fn initialize(
    #[cfg(feature = "workbuddy-desktop-qa-synthetic")] restrict_scene_network: impl FnOnce()
        -> Result<()>,
) -> Result<()> {
    let options = flags(std::env::args().skip(1))?;
    let exe = std::env::current_exe()?;
    let root = task_root(&exe)?;
    let owner = fs::metadata(&exe)?.uid();
    validate_directory(root, owner)?;
    #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
    let fixed_scene = options.scene.is_some();
    #[cfg(not(feature = "workbuddy-desktop-qa-synthetic"))]
    let fixed_scene = false;
    #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
    if fixed_scene {
        restrict_scene_network()?;
    }
    let directory = root.join(if fixed_scene {
        "qa-data-fixture-scenes"
    } else if SYNTHETIC {
        "qa-data-fixture"
    } else {
        "qa-data-live"
    });
    match DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let directory_lock = lock_directory(&directory, owner)?;
    validate_contents(&directory, owner, fixed_scene)?;
    CONFIG
        .set(Config {
            directory,
            _directory_lock: directory_lock,
            options,
        })
        .map_err(|_| anyhow!("WorkBuddy 桌面 QA 已初始化"))
}

pub(crate) fn data_dir() -> Result<&'static Path> {
    CONFIG
        .get()
        .map(|config| config.directory.as_path())
        .ok_or_else(|| anyhow!("WorkBuddy 桌面 QA 未初始化"))
}

pub(crate) fn stable_panel() -> bool {
    CONFIG
        .get()
        .is_some_and(|config| config.options.panel == PanelMode::Stable)
}

pub(crate) fn request_initial_panel() -> Option<PanelMode> {
    let mode = CONFIG.get()?.options.panel;
    (mode != PanelMode::Normal && !PANEL_REQUESTED.swap(true, Ordering::AcqRel)).then_some(mode)
}

#[cfg(feature = "workbuddy-desktop-qa-synthetic")]
pub(crate) fn fixture_scene() -> Option<scene::Scene> {
    CONFIG.get()?.options.scene
}

pub(crate) fn claim_renewal() -> Result<()> {
    if RENEWAL_ATTEMPTED.swap(true, Ordering::AcqRel) {
        bail!("本次 WorkBuddy 桌面 QA 已尝试一次必要续期，请重新授权");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum SampleOutcome {
    Published(Receipt),
    Existing,
    Rejected(Rejection),
}

fn record_sample(directory: &Path, wire: &[u8], readout: &Readout) -> Result<SampleOutcome> {
    let path = directory.join(SAMPLE);
    if path.symlink_metadata().is_ok() {
        return Ok(SampleOutcome::Existing);
    }
    let bytes = match qa_sample::encode_sample(wire, readout) {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(SampleOutcome::Rejected(reason)),
    };
    publish_sample(directory, &path, &bytes, readout)
}

fn publish_sample(
    directory: &Path,
    path: &Path,
    bytes: &[u8],
    readout: &Readout,
) -> Result<SampleOutcome> {
    let mut file = tempfile::Builder::new()
        .prefix(".tokenmeter-write-")
        .tempfile_in(directory)?;
    file.write_all(bytes)?;
    file.rewind()?;
    let mut staged = Vec::new();
    file.as_file_mut()
        .take(MAX_SAMPLE_BYTES as u64 + 1)
        .read_to_end(&mut staged)?;
    let receipt = qa_sample::verify_capture(&staged, readout)
        .map_err(|_| anyhow!("WorkBuddy 桌面 QA 去敏回放校验失败"))?;
    if staged != bytes {
        bail!("WorkBuddy 桌面 QA 去敏样本暂存内容不一致");
    }
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(SampleOutcome::Published(receipt)),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(SampleOutcome::Existing)
        }
        Err(error) => Err(error.error.into()),
    }
}

pub(crate) const VERIFY_SAMPLE_ARG: &str = "--workbuddy-qa-verify-sample";

pub(crate) fn verify_offline(
    expected: Option<&str>,
    input: impl Read,
) -> Result<Receipt, EvidenceError> {
    let expected = qa_sample::expected_sha(expected)?;
    let mut bytes = Vec::new();
    input
        .take(MAX_SAMPLE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| EvidenceError::InvalidEvidence)?;
    qa_sample::replay_registered(&bytes, Some(expected))
}

pub(crate) fn capture_personal_summary(wire: &[u8], readout: &Readout) {
    let Some(config) = CONFIG.get().filter(|config| config.options.capture_sample) else {
        return;
    };
    if SAMPLE_WRITTEN.load(Ordering::Acquire) {
        return;
    }
    match record_sample(&config.directory, wire, readout) {
        Ok(SampleOutcome::Published(receipt)) => {
            SAMPLE_WRITTEN.store(true, Ordering::Release);
            let _ = writeln!(io::stderr().lock(), "QA AC10 sample published {receipt}");
        }
        Ok(SampleOutcome::Existing) => SAMPLE_WRITTEN.store(true, Ordering::Release),
        Ok(SampleOutcome::Rejected(Rejection::UnsupportedShape)) => {
            log::warn!("WorkBuddy 桌面 QA 未取证：已知字段无法安全保真");
        }
        Ok(SampleOutcome::Rejected(Rejection::ReplayMismatch(diagnostic))) => {
            log::warn!("WorkBuddy 桌面 QA 未取证：去敏后回放结果与原读数不一致 reason={:?} projected_package_collision={} differing_fields={:?}",
                diagnostic.reason, diagnostic.projected_package_collision, diagnostic.differing_fields);
        }
        Err(_) => log::warn!("WorkBuddy 桌面 QA 未取证：去敏样本保存失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::{Command, Stdio};

    #[test]
    fn requires_exact_opt_in_and_only_named_flags() {
        let check = |args: &[&str]| flags(args.iter().map(|arg| (*arg).to_owned()));
        assert!(check(&[]).is_err());
        assert!(check(&["--workbuddy-desktop-qa", "--data=/tmp"]).is_err());
        assert!(check(&[
            "--workbuddy-desktop-qa",
            "--qa-show-panel",
            "--qa-show-panel"
        ])
        .is_err());
        assert_eq!(
            check(&["--workbuddy-desktop-qa"]).unwrap(),
            Options::default()
        );
        assert_eq!(
            check(&[
                "--workbuddy-desktop-qa",
                "--qa-capture-sample",
                "--qa-show-panel"
            ])
            .unwrap(),
            Options {
                panel: PanelMode::Stable,
                capture_sample: true,
                ..Options::default()
            }
        );
        assert_eq!(
            check(&["--workbuddy-desktop-qa", "--qa-observe-panel"])
                .unwrap()
                .panel,
            PanelMode::Observe
        );
        assert!(check(&[
            "--workbuddy-desktop-qa",
            "--qa-show-panel",
            "--qa-observe-panel"
        ])
        .is_err());
        assert!(check(&[
            "--workbuddy-desktop-qa",
            "--qa-observe-panel",
            "--qa-observe-panel"
        ])
        .is_err());
    }

    #[test]
    fn scene_selection_requires_synthetic_build_and_cannot_combine_with_capture() {
        let check = |tail: &[&str]| {
            flags(
                std::iter::once("--workbuddy-desktop-qa".to_owned())
                    .chain(tail.iter().map(|arg| (*arg).to_owned())),
            )
        };
        assert!(check(&["--qa-fixture=/tmp/input"]).is_err());
        assert!(check(&["--qa-fixture=single", "--qa-fixture=matrix"]).is_err());
        assert!(check(&["--qa-fixture=matrix", "--qa-capture-sample"]).is_err());
        assert_eq!(check(&["--qa-fixture=empty"]).is_ok(), SYNTHETIC);
        assert_eq!(check(&["--qa-fixture=single"]).is_ok(), SYNTHETIC);
        assert_eq!(
            check(&["--qa-fixture=matrix", "--qa-observe-panel"]).is_ok(),
            SYNTHETIC
        );
    }

    #[test]
    fn refuses_links_unknown_files_and_credentials_without_paired_key() -> Result<()> {
        let root = tempfile::tempdir()?;
        let data = root.path().join("data");
        DirBuilder::new().mode(0o700).create(&data)?;
        let owner = fs::metadata(&data)?.uid();
        validate_contents(&data, owner, false)?;
        let path = data.join("credentials.json");
        fs::write(&path, "{}")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(validate_contents(&data, owner, false).is_err());
        let key = data.join("credentials.key");
        fs::write(&key, [0; 32])?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        validate_contents(&data, owner, false)?;
        assert!(validate_contents(&data, owner, true).is_err());
        let linked = data.join("settings.json");
        fs::hard_link(&key, &linked)?;
        assert!(validate_contents(&data, owner, false).is_err());
        fs::remove_file(&linked)?;
        symlink(&path, &linked)?;
        assert!(validate_contents(&data, owner, false).is_err());
        fs::remove_file(&linked)?;
        fs::rename(&path, data.join("unknown.json"))?;
        assert!(validate_contents(&data, owner, false).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "private child entry for the directory lock regression"]
    fn directory_lock_child() -> Result<()> {
        let path = PathBuf::from(std::env::var_os("TOKENMETER_TEST_QA_LOCK_DIR").unwrap());
        let owner = fs::symlink_metadata(&path)?.uid();
        match lock_directory(&path, owner) {
            Ok(_lock) => {
                println!("QA_LOCK_ACQUIRED");
                if std::env::var_os("TOKENMETER_TEST_QA_LOCK_HOLD").is_some() {
                    io::stdin().read_line(&mut String::new())?;
                }
            }
            Err(error) if error.to_string().contains("已有实例") => println!("QA_LOCK_BUSY"),
            Err(error) => return Err(error),
        }
        Ok(())
    }

    #[test]
    fn directory_lock_survives_contention_and_releases_after_exit_or_crash() -> Result<()> {
        let data = tempfile::tempdir()?;
        fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700))?;
        let executable = std::env::current_exe()?;
        let child_command = || {
            let mut command = Command::new(&executable);
            command
                .args([
                    "--ignored",
                    "--exact",
                    "core::desktop_qa::tests::directory_lock_child",
                    "--nocapture",
                ])
                .env("TOKENMETER_TEST_QA_LOCK_DIR", data.path())
                .env_remove("TOKENMETER_TEST_QA_LOCK_HOLD");
            command
        };
        for crash in [false, true] {
            let mut holder = child_command()
                .env("TOKENMETER_TEST_QA_LOCK_HOLD", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let mut output = BufReader::new(holder.stdout.take().unwrap());
            let result = match (&mut output)
                .lines()
                .find_map(|line| line.ok().filter(|line| line.starts_with("QA_LOCK_")))
            {
                Some(line) if line == "QA_LOCK_ACQUIRED" => child_command().output(),
                _ => Err(io::Error::other("lock holder never acquired the directory")),
            };
            if crash {
                holder.kill()?;
            } else {
                drop(holder.stdin.take());
            }
            assert_eq!(holder.wait()?.success(), !crash);
            let contender = result?;
            assert!(contender.status.success());
            assert!(String::from_utf8(contender.stdout)?.contains("QA_LOCK_BUSY"));
            let restarted = child_command().output()?;
            assert!(restarted.status.success());
            assert!(String::from_utf8(restarted.stdout)?.contains("QA_LOCK_ACQUIRED"));
        }
        assert!(fs::read_dir(data.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn evidence_is_private_allowlisted_exact_and_never_overwritten() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let sample = br#"{"code":0,"data":{
            "TotalCredits":9007199254740993.123456789012345678,
            "authToken":"SYNTHETIC_PRIVATE_MARKER",
            "Packages":[{"PackageCode":"SYNTHETIC_PRIVATE_MARKER",
                "CycleTotalCapacity":"20.0000", "CycleFrozenCapacity":null,
                "CycleRemainCapacity":"1e-6"}],
            "CreditGroups":[{"Kind":"addon","Description":"SYNTHETIC_PRIVATE_MARKER","CycleRemainCapacity":2},
                {"Kind":"benefit","CycleRemainCapacity":0}]
        }}"#;
        let readout = readout(sample);
        assert!(matches!(
            record_sample(directory.path(), sample, &readout)?,
            SampleOutcome::Published(_)
        ));
        let path = directory.path().join(SAMPLE);
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        let bytes = fs::read_to_string(&path)?;
        assert!(!bytes.contains("SYNTHETIC_PRIVATE_MARKER"));
        let evidence: Value = serde_json::from_str(&bytes)?;
        let summary = &evidence["summary"];
        assert_eq!(
            summary["TotalCredits"].to_string(),
            "9007199254740993.123456789012345678"
        );
        assert_eq!(
            summary["Packages"][0],
            serde_json::json!({
                "CycleTotalCapacity":"20.0000", "CycleFrozenCapacity":null, "CycleRemainCapacity":"1e-6"
            })
        );
        assert_eq!(
            summary["CreditGroups"],
            serde_json::json!([
                {"Kind":"addon","CycleRemainCapacity":2}, {"Kind":"benefit", "CycleRemainCapacity":0}
            ])
        );
        assert_eq!(
            record_sample(directory.path(), b"ignored", &readout)?,
            SampleOutcome::Existing
        );
        assert_eq!(fs::read_to_string(path)?, bytes);
        Ok(())
    }

    fn readout(wire: &[u8]) -> Readout {
        crate::core::workbuddy::credits::qa_readout_for_test(wire).unwrap()
    }

    #[test]
    fn rejected_projection_leaves_first_sample_slot_available() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let ambiguous = br#"{"code":0,"data":{"Packages":[{"PackageCode":"one","CycleRemainCapacity":3},{"PackageCode":"two","CycleRemainCapacity":3}]}}"#;
        let original = readout(ambiguous);
        assert_eq!(original.available.to_string(), "6");
        assert!(matches!(
            record_sample(directory.path(), ambiguous, &original)?,
            SampleOutcome::Rejected(Rejection::ReplayMismatch(_))
        ));
        assert!(fs::read_dir(directory.path())?.next().is_none());

        let good =
            br#"{"code":0,"data":{"TotalCredits":1E3,"Packages":null,"CreditGroups":[null]}}"#;
        assert!(matches!(
            record_sample(directory.path(), good, &readout(good))?,
            SampleOutcome::Published(_)
        ));
        let saved = fs::read_to_string(directory.path().join(SAMPLE))?;
        assert!(saved.contains(r#""TotalCredits":1E3"#));
        assert!(saved.contains(r#""Packages":null"#));
        assert!(saved.contains(r#""CreditGroups":[null]"#));
        Ok(())
    }

    #[test]
    fn staged_replay_failure_does_not_publish_and_concurrent_publish_has_one_receipt() -> Result<()>
    {
        use sha2::{Digest, Sha256};
        use std::sync::Barrier;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join(SAMPLE);
        let first = br#"{"code":0,"data":{"TotalCredits":6,"Packages":[{"PackageCode":"one","CycleRemainCapacity":3},{"PackageCode":"two","CycleRemainCapacity":3}]}}"#;
        let second = br#"{"code":0,"data":{"TotalCredits":7}}"#;
        let first_readout = readout(first);
        let second_readout = readout(second);
        let first = qa_sample::encode_sample(first, &first_readout).unwrap();
        let second = qa_sample::encode_sample(second, &second_readout).unwrap();

        assert!(publish_sample(directory.path(), &path, &first, &second_readout).is_err());
        assert!(fs::read_dir(directory.path())?.next().is_none());

        let barrier = Barrier::new(2);
        let outcomes = std::thread::scope(|threads| {
            let jobs =
                [(&first, &first_readout), (&second, &second_readout)].map(|(bytes, original)| {
                    let barrier = &barrier;
                    let path = &path;
                    let directory = directory.path();
                    threads.spawn(move || {
                        barrier.wait();
                        publish_sample(directory, path, bytes, original)
                    })
                });
            jobs.map(|job| job.join().unwrap().unwrap())
        });
        let [winner] = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                SampleOutcome::Published(receipt) => Some(receipt),
                _ => None,
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert!(outcomes.contains(&SampleOutcome::Existing));
        let saved = fs::read(&path)?;
        assert!(saved == first || saved == second);
        let expected = format!("{:x}", Sha256::digest(&saved));
        assert_eq!(
            *winner,
            verify_offline(Some(&expected), saved.as_slice()).unwrap()
        );
        assert_eq!(
            verify_offline(None, saved.as_slice()),
            Err(EvidenceError::DigestRequired)
        );
        assert_eq!(
            verify_offline(Some("invalid"), saved.as_slice()),
            Err(EvidenceError::InvalidDigest)
        );
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }
}
