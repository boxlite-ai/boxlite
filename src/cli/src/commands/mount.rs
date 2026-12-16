use std::borrow::Cow;
use std::io::Write;
use std::path::PathBuf;

use boxlite::{BoxliteError, MountInfo, MountOptions, experimental::ExperimentalFeature};
use clap::{Args, Subcommand, ValueEnum};
use tabled::Tabled;

use crate::cli::GlobalFlags;
use crate::formatter::{self, OutputFormat};

#[derive(Args, Debug)]
pub struct MountArgs {
    #[command(subcommand)]
    command: MountCommand,
}

/// What `mount add --source` names.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum MountSourceType {
    /// A local managed volume, by ID or name
    Volume,
    /// A directory on the host
    Bind,
}

#[derive(Subcommand, Debug)]
enum MountCommand {
    /// Add a host directory or local managed volume to a box
    ///
    /// A running box mounts it after guest confirmation. A stopped box
    /// stays stopped and saves a `configured` declaration for its next start.
    Add {
        /// Box ID or name
        #[arg(value_name = "BOX")]
        box_id: String,
        /// What `--source` names: a managed volume or a host directory
        #[arg(long = "type", value_name = "TYPE", value_enum)]
        source_type: MountSourceType,
        /// A local managed volume ID or name, or a host directory to deliver
        ///
        /// A host directory must exist when added and whenever the box starts.
        /// With `--url`, it is a directory on the server host.
        #[arg(long, value_name = "SOURCE")]
        source: String,
        /// Existing directory inside the volume to mount instead of the whole volume
        ///
        /// A relative path without `..` or symbolic links. It must exist when
        /// added and whenever the box starts.
        #[arg(long, value_name = "SUB_PATH")]
        sub_path: Option<String>,
        /// Absolute container path to mount at
        #[arg(long = "target", alias = "box-path", value_name = "CONTAINER_PATH")]
        box_path: PathBuf,
        /// Deny writes from the box
        #[arg(long)]
        read_only: bool,
    },
    /// Remove the mount at a container path
    ///
    /// A running box detaches it lazily, preserving open files. A stopped box
    /// only drops the declaration; later starts do not deliver it again.
    Rm {
        /// Box ID or name
        #[arg(value_name = "BOX")]
        box_id: String,
        /// Container path of the mount to remove
        #[arg(long = "target", alias = "box-path", value_name = "CONTAINER_PATH")]
        box_path: PathBuf,
    },
    /// List the mounts of a box
    ///
    /// `configured` is saved for the next start. `preparing`, `mounted` and
    /// `detaching` are the last committed progress of the current run;
    /// `mounted` means the guest confirmed the mount. Does not start the box.
    Ls {
        /// Box ID or name
        #[arg(value_name = "BOX")]
        box_id: String,
        #[arg(long, value_enum, default_value = "table")]
        format: OutputFormat,
    },
    /// Show the mount at a container path
    ///
    /// A target without a mount prints `null` as JSON. A stopped box reports
    /// the declaration of its next start and is not started.
    Inspect {
        /// Box ID or name
        #[arg(value_name = "BOX")]
        box_id: String,
        /// Container path of the mount to show
        #[arg(long = "target", alias = "box-path", value_name = "CONTAINER_PATH")]
        box_path: PathBuf,
        #[arg(long, value_enum, default_value = "table")]
        format: OutputFormat,
    },
}

#[derive(Tabled)]
struct MountRow<'a> {
    #[tabled(rename = "SOURCE")]
    source: Cow<'a, str>,
    #[tabled(rename = "TARGET")]
    target: std::path::Display<'a>,
    #[tabled(rename = "MODE")]
    mode: &'static str,
    #[tabled(rename = "STATE")]
    state: boxlite::MountState,
}

impl<'a> From<&'a MountInfo> for MountRow<'a> {
    fn from(info: &'a MountInfo) -> Self {
        Self {
            source: match &info.managed_volume {
                Some(volume) => Cow::Owned(format!("volume:{volume}")),
                None => info.source.to_string_lossy(),
            },
            target: info.target.display(),
            mode: if info.read_only { "ro" } else { "rw" },
            state: info.state,
        }
    }
}

fn print_mounts<'a, T>(value: &'a T, format: OutputFormat) -> anyhow::Result<()>
where
    T: serde::Serialize,
    &'a T: IntoIterator<Item = &'a MountInfo>,
{
    formatter::print_output(&mut std::io::stdout().lock(), value, format, |writer, _| {
        let table = formatter::create_table(value.into_iter().map(MountRow::from));
        writeln!(writer, "{table}")?;
        Ok(())
    })
}

/// The request for `mount add`. `--sub-path` selects a directory of a volume,
/// so it cannot accompany a host directory. Built before the runtime is created,
/// so a refused combination fails without any request.
fn add_request(
    source_type: MountSourceType,
    source: &str,
    sub_path: Option<String>,
    target: PathBuf,
    read_only: bool,
) -> anyhow::Result<MountOptions> {
    match source_type {
        MountSourceType::Bind => {
            anyhow::ensure!(sub_path.is_none(), "--sub-path requires --type volume");
            Ok(MountOptions {
                source: PathBuf::from(source),
                target,
                read_only,
                managed_volume: None,
                sub_path: None,
            })
        }
        MountSourceType::Volume => Ok(MountOptions {
            source: PathBuf::new(),
            target,
            read_only,
            managed_volume: Some(source.to_owned()),
            sub_path,
        }),
    }
}

/// What a `mount` subcommand does once its Box is resolved.
enum Operation {
    Add(MountOptions),
    Remove(PathBuf),
    List(OutputFormat),
    Inspect(PathBuf, OutputFormat),
}

pub async fn execute(args: MountArgs, global: &GlobalFlags) -> anyhow::Result<()> {
    global
        .experimental_features()
        .require(ExperimentalFeature::NativeVmm)?;
    let (box_id, operation) = match args.command {
        MountCommand::Add {
            box_id,
            source_type,
            source,
            sub_path,
            box_path,
            read_only,
        } => (
            box_id,
            Operation::Add(add_request(
                source_type,
                &source,
                sub_path,
                box_path,
                read_only,
            )?),
        ),
        MountCommand::Rm { box_id, box_path } => (box_id, Operation::Remove(box_path)),
        MountCommand::Ls { box_id, format } => (box_id, Operation::List(format)),
        MountCommand::Inspect {
            box_id,
            box_path,
            format,
        } => (box_id, Operation::Inspect(box_path, format)),
    };
    let runtime = global.create_runtime()?;
    let handle = runtime
        .get(&box_id)
        .await?
        .ok_or_else(|| BoxliteError::NotFound(format!("box {box_id}")))?;
    let mount = handle.mount();
    match operation {
        Operation::Add(request) => {
            let info = mount.add(request).await?;
            print_mounts(&Some(info), OutputFormat::Table)
        }
        Operation::Remove(target) => Ok(mount.remove(target).await?),
        Operation::List(format) => print_mounts(&mount.list().await?, format),
        Operation::Inspect(target, format) => print_mounts(&mount.get(target).await?, format),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use assert_cmd::Command;
    use boxlite::MountOptions;
    use clap::error::ErrorKind;
    use predicates::prelude::PredicateBooleanExt;
    use predicates::str::contains;

    use super::{MountArgs, MountCommand, add_request};

    /// The request `mount add` builds from `argv`, before any Box is resolved.
    fn add_request_from(
        argv: impl IntoIterator<Item = &'static str>,
    ) -> anyhow::Result<MountOptions> {
        let parsed = crate::cli::try_parse_from(argv)?;
        match parsed.command {
            crate::cli::Commands::Mount(MountArgs {
                command:
                    MountCommand::Add {
                        source_type,
                        source,
                        sub_path,
                        box_path,
                        read_only,
                        ..
                    },
            }) => add_request(source_type, &source, sub_path, box_path, read_only),
            _ => unreachable!("parsed `mount add`"),
        }
    }

    #[test]
    fn mount_add_requires_a_type_and_a_source() {
        for (flags, expected) in [
            (
                vec!["--source", "data", "--target", "/data"],
                ErrorKind::MissingRequiredArgument,
            ),
            (
                vec!["--type", "volume", "--target", "/data"],
                ErrorKind::MissingRequiredArgument,
            ),
            (
                vec!["--type", "host", "--source", "data", "--target", "/data"],
                ErrorKind::InvalidValue,
            ),
        ] {
            let mut argv = vec!["boxlite", "mount", "add", "box"];
            argv.extend(flags);
            let error = crate::cli::try_parse_from(argv).unwrap_err();
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    #[test]
    fn mount_add_passes_a_volume_sub_path_to_the_request() {
        let request = add_request_from([
            "boxlite",
            "mount",
            "add",
            "box",
            "--type",
            "volume",
            "--source",
            "data",
            "--sub-path",
            "team/backend",
            "--target",
            "/work",
        ])
        .unwrap();
        assert_eq!(request.managed_volume.as_deref(), Some("data"));
        assert_eq!(request.sub_path.as_deref(), Some("team/backend"));
        assert!(request.source.as_os_str().is_empty());
    }

    #[test]
    fn mount_add_passes_a_host_directory_as_the_source() {
        let request = add_request_from([
            "boxlite",
            "mount",
            "add",
            "box",
            "--type",
            "bind",
            "--source",
            "/srv/data",
            "--box-path",
            "/work",
            "--read-only",
        ])
        .unwrap();
        assert_eq!(request.source, PathBuf::from("/srv/data"));
        assert_eq!(request.target, PathBuf::from("/work"));
        assert!(request.read_only);
        assert_eq!(request.managed_volume, None);
        assert_eq!(request.sub_path, None);
    }

    #[test]
    fn mount_add_refuses_a_sub_path_for_a_host_directory() {
        let error = add_request_from([
            "boxlite",
            "mount",
            "add",
            "box",
            "--type",
            "bind",
            "--source",
            "/srv/data",
            "--sub-path",
            "team",
            "--target",
            "/work",
        ])
        .unwrap_err();
        assert_eq!(error.to_string(), "--sub-path requires --type volume");
    }

    #[test]
    fn mount_add_refuses_a_sub_path_for_a_host_directory_before_resolving_the_box() {
        let cli = crate::ssh_cloud_fixture::cli_executable();
        Command::new(&cli)
            .env("BOXLITE_EXPERIMENTAL", "native-vmm")
            .args([
                "--url",
                "http://127.0.0.1:1",
                "mount",
                "add",
                "missing-box",
                "--type",
                "bind",
                "--source",
                "/srv/data",
                "--sub-path",
                "team",
                "--target",
                "/work",
            ])
            .assert()
            .failure()
            .stderr(
                contains("--sub-path requires --type volume").and(contains("missing-box").not()),
            );
    }

    #[test]
    fn runtime_mount_command_is_hidden_until_opted_in() {
        let cli = crate::ssh_cloud_fixture::cli_executable();
        Command::new(&cli)
            .env_remove("BOXLITE_EXPERIMENTAL")
            .arg("--help")
            .assert()
            .success()
            .stdout(contains("runtime directory mounts").not());
        Command::new(&cli)
            .env_remove("BOXLITE_EXPERIMENTAL")
            .args(["mount", "ls", "box"])
            .assert()
            .failure()
            .stderr(contains("BOXLITE_EXPERIMENTAL=native-vmm"));
        Command::new(&cli)
            .env("BOXLITE_EXPERIMENTAL", "native-vmm")
            .arg("--help")
            .assert()
            .success()
            .stdout(contains("runtime directory mounts"));
        for (features, visible) in [(None, false), (Some("native-vmm"), true)] {
            let mut command = Command::new(&cli);
            match features {
                Some(value) => command.env("BOXLITE_EXPERIMENTAL", value),
                None => command.env_remove("BOXLITE_EXPERIMENTAL"),
            };
            let output = command.args(["completion", "bash"]).output().unwrap();
            assert!(output.status.success());
            let completion = String::from_utf8(output.stdout).unwrap();
            assert_eq!(completion.contains("boxlite,mount)"), visible);
        }
    }
}
