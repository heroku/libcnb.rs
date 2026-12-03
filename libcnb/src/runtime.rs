use crate::build::{BuildContext, InnerBuildResult};
use crate::buildpack::Buildpack;
use crate::data::buildpack::BuildpackApi;
use crate::detect::{DetectContext, InnerDetectResult};
use crate::error::Error;
use crate::platform::Platform;
use crate::sbom::cnb_sbom_path;
#[cfg(feature = "trace")]
use crate::tracing::init_tracing;
use crate::util::is_not_found_error_kind;
use crate::{LIBCNB_SUPPORTED_BUILDPACK_API, Target, TomlFileError, exit_code};
use libcnb_common::toml_file::{read_toml_file, write_toml_file};
use libcnb_data::buildpack::ComponentBuildpackDescriptor;
use libcnb_data::execution_environment::ExecutionEnvironment;
use libcnb_data::store::Store;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::{env, fs};

pub(crate) enum ExecutionPhase {
    Detect(DetectArgs),
    Build(BuildArgs),
}
/// Main entry point for this framework.
///
/// The Buildpack API requires us to have separate entry points for each of `bin/{detect,build}`.
/// In order to save the compile time and buildpack size of having two very similar binaries, a
/// single binary is built instead, with the filename by which it is invoked being used to determine
/// the mode in which it is being run. The desired filenames are then created as symlinks or
/// hard links to this single binary.
///
/// Currently symlinks are recommended over hard hard links due to [buildpacks/pack#1286](https://github.com/buildpacks/pack/issues/1286).
///
/// Don't implement this directly and use the [`buildpack_main`] macro instead!
#[doc(hidden)]
pub fn libcnb_runtime<B: Buildpack>(buildpack: &B) {
    // Before we do anything else, we must validate that the Buildpack's API version
    // matches that supported by libcnb, to improve the UX in cases where the lifecycle
    // passes us arguments or env vars we don't expect, due to changes between API versions.
    // We use a cut-down buildpack descriptor type, to ensure we can still read the API
    // version even if the rest of buildpack.toml doesn't match the spec (or the buildpack's
    // chosen custom `metadata` type).
    match read_buildpack_descriptor::<BuildpackDescriptorApiOnly, B::Error>() {
        Ok(buildpack_descriptor) => {
            if buildpack_descriptor.api != LIBCNB_SUPPORTED_BUILDPACK_API {
                eprintln!("Error: Cloud Native Buildpack API mismatch");
                eprintln!(
                    "This buildpack uses Cloud Native Buildpacks API version {} (specified in buildpack.toml).",
                    buildpack_descriptor.api,
                );
                eprintln!(
                    "However, the underlying libcnb.rs library only supports CNB API {LIBCNB_SUPPORTED_BUILDPACK_API}."
                );
                exit(exit_code::GENERIC_CNB_API_VERSION_ERROR)
            }
        }
        Err(libcnb_error) => {
            // This case will likely never occur, since Pack/lifecycle validates each buildpack's
            // `buildpack.toml` before the buildpack even runs, so the file being missing or the
            // `api` key not being set will have already resulted in an error much earlier.
            eprintln!("Error: Unable to determine Buildpack API version");
            eprintln!("Cause: {libcnb_error}");
            exit(exit_code::GENERIC_CNB_API_VERSION_ERROR);
        }
    }

    let args: Vec<String> = env::args().collect();

    // Using `std::env::args()` instead of `std::env::current_exe()` since the latter resolves
    // symlinks to their target on some platforms, whereas we need the original filename.
    let current_exe = args.first();
    let current_exe_file_name = current_exe
        .map(Path::new)
        .and_then(Path::file_name)
        .and_then(OsStr::to_str);

    let execution_phase = match current_exe_file_name {
        Some("detect") => {
            ExecutionPhase::Detect(DetectArgs::parse(&args).unwrap_or_else(|parse_error| {
                match parse_error {
                    DetectArgsParseError::InvalidArguments => {
                        eprintln!("Usage: detect <platform_dir> <buildplan>");
                        eprintln!(
                            "https://github.com/buildpacks/spec/blob/main/buildpack.md#detection"
                        );
                        exit(exit_code::GENERIC_UNSPECIFIED_ERROR);
                    }
                }
            }))
        }
        Some("build") => {
            ExecutionPhase::Build(BuildArgs::parse(&args).unwrap_or_else(|parse_error| {
                match parse_error {
                    BuildArgsParseError::InvalidArguments => {
                        eprintln!("Usage: build <layers> <platform> <plan>");
                        eprintln!(
                            "https://github.com/buildpacks/spec/blob/main/buildpack.md#build"
                        );
                        exit(exit_code::GENERIC_UNSPECIFIED_ERROR);
                    }
                }
            }))
        }
        other => {
            eprintln!(
                "Error: Expected the name of this executable to be 'detect' or 'build', but it was '{}'",
                other.unwrap_or("<unknown>")
            );
            eprintln!("The executable name is used to determine the current buildpack phase.");
            eprintln!(
                "You might want to create 'detect' and 'build' links to this executable and run those instead."
            );
            exit(exit_code::GENERIC_UNEXPECTED_EXECUTABLE_NAME_ERROR)
        }
    };

    // read the buildpack descriptor early so we can initialize tracing
    let buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata> =
        match read_buildpack_descriptor() {
            Ok(descriptor) => descriptor,
            Err(libcnb_error) => {
                // note: we won't get tracing here since we haven't initialized it yet
                buildpack.on_error(libcnb_error);
                exit(exit_code::GENERIC_UNSPECIFIED_ERROR);
            }
        };

    // IMPORTANT: You must drop this before calling exit(<code>)
    #[cfg(feature = "trace")]
    let buildpack_trace = init_tracing(&buildpack_descriptor.buildpack, &execution_phase);

    let exit_code = run_phase(buildpack, buildpack_descriptor, execution_phase);

    #[cfg(feature = "trace")]
    drop(buildpack_trace);
    exit(exit_code)
}

/// Runs the given phase and returns its exit code, calling [`Buildpack::on_error`] on failure.
///
/// `on_error` must run while the phase span is still entered. Events emitted outside of any
/// span are dropped by the OpenTelemetry layer, so telemetry recorded by `on_error`
/// implementations would otherwise never be exported.
fn run_phase<B: Buildpack>(
    buildpack: &B,
    buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata>,
    execution_phase: ExecutionPhase,
) -> i32 {
    let on_error = |libcnb_error| {
        buildpack.on_error(libcnb_error);
        exit_code::GENERIC_UNSPECIFIED_ERROR
    };

    match execution_phase {
        ExecutionPhase::Detect(detect_args) => in_span(detect_span, |span| {
            run_detect(buildpack, buildpack_descriptor, detect_args, span).unwrap_or_else(on_error)
        }),
        ExecutionPhase::Build(build_args) => in_span(build_span, |span| {
            run_build(buildpack, buildpack_descriptor, build_args, span).unwrap_or_else(on_error)
        }),
    }
}

#[cfg(feature = "trace")]
type PhaseSpan = tracing::Span;
#[cfg(not(feature = "trace"))]
type PhaseSpan = ();

/// Creates a span with `new_span` and calls `f` with it entered, passing the span so `f` can
/// record fields on it.
#[cfg_attr(not(feature = "trace"), expect(clippy::let_unit_value))]
fn in_span<R>(new_span: fn() -> PhaseSpan, f: impl FnOnce(&PhaseSpan) -> R) -> R {
    let span = new_span();
    #[cfg(feature = "trace")]
    let _entered = span.enter();
    f(&span)
}

/// Detect entry point for this framework.
///
/// Exposed only to allow for advanced use-cases where detect is programmatically invoked.
#[doc(hidden)]
pub fn libcnb_runtime_detect<B: Buildpack>(
    buildpack: &B,
    buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata>,
    args: DetectArgs,
) -> crate::Result<i32, B::Error> {
    in_span(detect_span, |span| {
        run_detect(buildpack, buildpack_descriptor, args, span)
    })
}

#[cfg(feature = "trace")]
fn detect_span() -> PhaseSpan {
    tracing::info_span!("libcnb-detect", failed = true)
}

#[cfg(not(feature = "trace"))]
fn detect_span() -> PhaseSpan {}

/// Runs the detect phase, recording its outcome on `span`.
#[cfg_attr(
    not(feature = "trace"),
    expect(unused_variables, clippy::trivially_copy_pass_by_ref)
)]
fn run_detect<B: Buildpack>(
    buildpack: &B,
    buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata>,
    args: DetectArgs,
    span: &PhaseSpan,
) -> crate::Result<i32, B::Error> {
    #[cfg(feature = "trace")]
    let trace_error =
        |error: &Error<<B as Buildpack>::Error>| tracing::error!(?error, "libcnb-detect-error");
    #[cfg(not(feature = "trace"))]
    let trace_error = |_: &Error<<B as Buildpack>::Error>| {};

    let app_dir = env::current_dir()
        .map_err(Error::CannotDetermineAppDirectory)
        .inspect_err(trace_error)?;

    let buildpack_dir = read_buildpack_dir().inspect_err(trace_error)?;

    let platform = B::Platform::from_path(&args.platform_dir_path)
        .map_err(Error::CannotCreatePlatformFromPath)
        .inspect_err(trace_error)?;

    let build_plan_path = args.build_plan_path;

    let target = context_target().inspect_err(trace_error)?;

    let detect_context = DetectContext {
        execution_environment: context_execution_environment(env::var("CNB_EXEC_ENV"))
            .inspect_err(trace_error)?,
        app_dir,
        buildpack_dir,
        target,
        platform,
        buildpack_descriptor,
    };

    let detect_result = buildpack.detect(detect_context).inspect_err(trace_error)?;

    match detect_result.0 {
        InnerDetectResult::Fail => {
            #[cfg(feature = "trace")]
            tracing::info!("libcnb-detect-failed");
            Ok(exit_code::DETECT_DETECTION_FAILED)
        }
        InnerDetectResult::Pass { build_plan } => {
            if let Some(build_plan) = build_plan {
                write_toml_file(&build_plan, build_plan_path)
                    .map_err(Error::CannotWriteBuildPlan)
                    .inspect_err(trace_error)?;
            }
            #[cfg(feature = "trace")]
            {
                span.record("failed", false);
                tracing::info!("libcnb-detect-passed");
            }
            Ok(exit_code::DETECT_DETECTION_PASSED)
        }
    }
}

/// Build entry point for this framework.
///
/// Exposed only to allow for advanced use-cases where build is programmatically invoked.
#[doc(hidden)]
pub fn libcnb_runtime_build<B: Buildpack>(
    buildpack: &B,
    buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata>,
    args: BuildArgs,
) -> crate::Result<i32, B::Error> {
    in_span(build_span, |span| {
        run_build(buildpack, buildpack_descriptor, args, span)
    })
}

#[cfg(feature = "trace")]
fn build_span() -> PhaseSpan {
    tracing::info_span!("libcnb-build", failed = true)
}

#[cfg(not(feature = "trace"))]
fn build_span() -> PhaseSpan {}

/// Runs the build phase, recording its outcome on `span`.
#[cfg_attr(
    not(feature = "trace"),
    expect(unused_variables, clippy::trivially_copy_pass_by_ref)
)]
fn run_build<B: Buildpack>(
    buildpack: &B,
    buildpack_descriptor: ComponentBuildpackDescriptor<<B as Buildpack>::Metadata>,
    args: BuildArgs,
    span: &PhaseSpan,
) -> crate::Result<i32, B::Error> {
    let layers_dir = args.layers_dir_path;

    #[cfg(feature = "trace")]
    let trace_error =
        |error: &Error<<B as Buildpack>::Error>| tracing::error!(?error, "libcnb-build-error");
    #[cfg(not(feature = "trace"))]
    let trace_error = |_: &Error<<B as Buildpack>::Error>| {};

    let app_dir = env::current_dir()
        .map_err(Error::CannotDetermineAppDirectory)
        .inspect_err(trace_error)?;

    let buildpack_dir = read_buildpack_dir().inspect_err(trace_error)?;

    let platform = Platform::from_path(&args.platform_dir_path)
        .map_err(Error::CannotCreatePlatformFromPath)
        .inspect_err(trace_error)?;

    let buildpack_plan = read_toml_file(&args.buildpack_plan_path)
        .map_err(Error::CannotReadBuildpackPlan)
        .inspect_err(trace_error)?;

    let store = match read_toml_file::<Store>(layers_dir.join("store.toml")) {
        Err(TomlFileError::IoError(io_error)) if is_not_found_error_kind(&io_error) => Ok(None),
        other => other.map(Some),
    }
    .map_err(Error::CannotReadStore)
    .inspect_err(trace_error)?;

    let target = context_target().inspect_err(trace_error)?;

    let build_context = BuildContext {
        execution_environment: context_execution_environment(env::var("CNB_EXEC_ENV"))
            .inspect_err(trace_error)?,
        layers_dir: layers_dir.clone(),
        app_dir,
        platform,
        target,
        buildpack_plan,
        buildpack_dir,
        buildpack_descriptor,
        store,
    };

    let build_result = buildpack.build(build_context).inspect_err(trace_error)?;

    match build_result.0 {
        InnerBuildResult::Pass {
            launch,
            store,
            build_sboms,
            launch_sboms,
        } => {
            if let Some(launch) = launch {
                write_toml_file(&launch, layers_dir.join("launch.toml"))
                    .map_err(Error::CannotWriteLaunch)
                    .inspect_err(trace_error)?;
            }

            if let Some(store) = store {
                write_toml_file(&store, layers_dir.join("store.toml"))
                    .map_err(Error::CannotWriteStore)
                    .inspect_err(trace_error)?;
            }

            for build_sbom in build_sboms {
                fs::write(
                    cnb_sbom_path(&build_sbom.format, &layers_dir, "build"),
                    &build_sbom.data,
                )
                .map_err(Error::CannotWriteBuildSbom)
                .inspect_err(trace_error)?;
            }

            for launch_sbom in launch_sboms {
                fs::write(
                    cnb_sbom_path(&launch_sbom.format, &layers_dir, "launch"),
                    &launch_sbom.data,
                )
                .map_err(Error::CannotWriteLaunchSbom)
                .inspect_err(trace_error)?;
            }

            #[cfg(feature = "trace")]
            {
                span.record("failed", false);
                tracing::info!("libcnb-build-success");
            }
            Ok(exit_code::GENERIC_SUCCESS)
        }
    }
}

// A partial representation of buildpack.toml that contains only the Buildpack API version,
// so that the version can still be read when the buildpack descriptor doesn't match the
// supported spec version.
#[derive(Deserialize)]
struct BuildpackDescriptorApiOnly {
    api: BuildpackApi,
}

#[doc(hidden)]
pub struct DetectArgs {
    pub platform_dir_path: PathBuf,
    pub build_plan_path: PathBuf,
}

impl DetectArgs {
    pub fn parse(args: &[String]) -> Result<Self, DetectArgsParseError> {
        if let [_, platform_dir_path, build_plan_path] = args {
            Ok(Self {
                platform_dir_path: PathBuf::from(platform_dir_path),
                build_plan_path: PathBuf::from(build_plan_path),
            })
        } else {
            Err(DetectArgsParseError::InvalidArguments)
        }
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub enum DetectArgsParseError {
    InvalidArguments,
}

#[doc(hidden)]
pub struct BuildArgs {
    pub layers_dir_path: PathBuf,
    pub platform_dir_path: PathBuf,
    pub buildpack_plan_path: PathBuf,
}

impl BuildArgs {
    pub fn parse(args: &[String]) -> Result<Self, BuildArgsParseError> {
        if let [_, layers_dir_path, platform_dir_path, buildpack_plan_path] = args {
            Ok(Self {
                layers_dir_path: PathBuf::from(layers_dir_path),
                platform_dir_path: PathBuf::from(platform_dir_path),
                buildpack_plan_path: PathBuf::from(buildpack_plan_path),
            })
        } else {
            Err(BuildArgsParseError::InvalidArguments)
        }
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub enum BuildArgsParseError {
    InvalidArguments,
}

fn read_buildpack_dir<E: Debug>() -> crate::Result<PathBuf, E> {
    env::var("CNB_BUILDPACK_DIR")
        .map_err(Error::CannotDetermineBuildpackDirectory)
        .map(PathBuf::from)
}

fn read_buildpack_descriptor<BD: DeserializeOwned, E: Debug>() -> crate::Result<BD, E> {
    read_buildpack_dir().and_then(|buildpack_dir| {
        read_toml_file(buildpack_dir.join("buildpack.toml"))
            .map_err(Error::CannotReadBuildpackDescriptor)
    })
}

fn context_target<E>() -> crate::Result<Target, E>
where
    E: Debug,
{
    let os = env::var("CNB_TARGET_OS").map_err(Error::CannotDetermineTargetOs)?;
    let arch = env::var("CNB_TARGET_ARCH").map_err(Error::CannotDetermineTargetArch)?;
    let arch_variant = env::var("CNB_TARGET_ARCH_VARIANT").ok();
    // Whilst the Buildpack API spec says these env vars are optional they will always be set in
    // practice, so we treat them as mandatory to improve buildpack author UX. See:
    // https://github.com/heroku/libcnb.rs/issues/820
    let distro_name =
        env::var("CNB_TARGET_DISTRO_NAME").map_err(Error::CannotDetermineTargetDistroName)?;
    let distro_version =
        env::var("CNB_TARGET_DISTRO_VERSION").map_err(Error::CannotDetermineTargetDistroVersion)?;

    Ok(Target {
        os,
        arch,
        arch_variant,
        distro_name,
        distro_version,
    })
}

fn context_execution_environment<E: Debug>(
    value: Result<String, env::VarError>,
) -> crate::Result<ExecutionEnvironment, E> {
    match value {
        Ok(value) => value.parse().map_err(Error::InvalidExecutionEnvironment),
        Err(env::VarError::NotPresent) => Ok(ExecutionEnvironment::default()),
        Err(error) => Err(Error::CannotDetermineExecutionEnvironment(error)),
    }
}

#[cfg(test)]
mod execution_environment_tests {
    use super::context_execution_environment;
    use std::env::VarError;

    #[test]
    fn selected_value_is_preserved() {
        for value in ["production", "test", "custom", "日本語", "*"] {
            assert_eq!(
                context_execution_environment::<()>(Ok(value.to_string()))
                    .unwrap()
                    .as_ref(),
                value
            );
        }
    }

    #[test]
    fn absent_value_defaults_to_production() {
        assert_eq!(
            context_execution_environment::<()>(Err(VarError::NotPresent))
                .unwrap()
                .as_ref(),
            "production"
        );
    }

    #[test]
    fn invalid_selected_value_is_rejected() {
        for value in ["invalid/name", "", " \n", "test environment"] {
            assert!(matches!(
                context_execution_environment::<()>(Ok(value.to_string())),
                Err(crate::Error::InvalidExecutionEnvironment(_))
            ));
        }
    }

    #[test]
    fn non_unicode_value_is_rejected() {
        assert!(matches!(
            context_execution_environment::<()>(Err(VarError::NotUnicode(
                std::ffi::OsString::from("invalid")
            ))),
            Err(crate::Error::CannotDetermineExecutionEnvironment(
                VarError::NotUnicode(_)
            ))
        ));
    }

    struct ContextBuildpack;

    #[allow(clippy::panic_in_result_fn)]
    impl crate::Buildpack for ContextBuildpack {
        type Platform = crate::generic::GenericPlatform;
        type Metadata = crate::generic::GenericMetadata;
        type Error = crate::generic::GenericError;

        fn detect(
            &self,
            context: crate::detect::DetectContext<Self>,
        ) -> crate::Result<crate::detect::DetectResult, Self::Error> {
            assert_eq!(
                context.execution_environment.as_ref(),
                &std::env::var("EXPECTED_EXEC_ENV").unwrap()
            );
            crate::detect::DetectResultBuilder::pass().build()
        }

        fn build(
            &self,
            context: crate::build::BuildContext<Self>,
        ) -> crate::Result<crate::build::BuildResult, Self::Error> {
            assert_eq!(
                context.execution_environment.as_ref(),
                &std::env::var("EXPECTED_EXEC_ENV").unwrap()
            );
            crate::build::BuildResultBuilder::new().build()
        }
    }

    #[test]
    fn runtime_context_helper() {
        if std::env::var_os("LIBCNB_TEST_EXEC_ENV").is_none() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let plan = directory.path().join("plan.toml");
        std::fs::write(&plan, "").unwrap();
        let descriptor = || {
            toml::from_str("api = \"0.12\"\n[buildpack]\nid = \"libcnb/test\"\nversion = \"1.0.0\"")
                .unwrap()
        };
        let detect = super::libcnb_runtime_detect(
            &ContextBuildpack,
            descriptor(),
            super::DetectArgs {
                platform_dir_path: directory.path().to_path_buf(),
                build_plan_path: plan.clone(),
            },
        );
        let build = super::libcnb_runtime_build(
            &ContextBuildpack,
            descriptor(),
            super::BuildArgs {
                platform_dir_path: directory.path().to_path_buf(),
                layers_dir_path: directory.path().to_path_buf(),
                buildpack_plan_path: plan,
            },
        );
        match std::env::var("EXPECTED_ERROR").as_deref() {
            Ok("invalid-name") => {
                assert!(matches!(
                    detect,
                    Err(crate::Error::InvalidExecutionEnvironment(_))
                ));
                assert!(matches!(
                    build,
                    Err(crate::Error::InvalidExecutionEnvironment(_))
                ));
            }
            Ok("non-unicode") => {
                assert!(matches!(
                    detect,
                    Err(crate::Error::CannotDetermineExecutionEnvironment(
                        VarError::NotUnicode(_)
                    ))
                ));
                assert!(matches!(
                    build,
                    Err(crate::Error::CannotDetermineExecutionEnvironment(
                        VarError::NotUnicode(_)
                    ))
                ));
            }
            Err(VarError::NotPresent) => {
                assert_eq!(detect.unwrap(), 0);
                assert_eq!(build.unwrap(), 0);
            }
            other => panic!("unexpected expected error: {other:?}"),
        }
        println!("runtime context assertions completed");
    }

    #[test]
    fn runtime_contexts_receive_selected_environment() {
        let mut values = vec![
            (None, None),
            (Some(std::ffi::OsString::from("production")), None),
            (Some("test".into()), None),
            (Some("custom".into()), None),
            (Some("".into()), Some("invalid-name")),
            (Some(" \n".into()), Some("invalid-name")),
            (Some("test environment".into()), Some("invalid-name")),
            (Some("invalid/name".into()), Some("invalid-name")),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            values.push((
                Some(std::ffi::OsString::from_vec(vec![0xff])),
                Some("non-unicode"),
            ));
        }
        for (value, expected_error) in values {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "runtime::execution_environment_tests::runtime_context_helper",
                    "--nocapture",
                ])
                .env_clear()
                .env("LIBCNB_TEST_EXEC_ENV", "1")
                .env("CNB_BUILDPACK_DIR", ".")
                .env("CNB_TARGET_OS", "linux")
                .env("CNB_TARGET_ARCH", "amd64")
                .env("CNB_TARGET_DISTRO_NAME", "ubuntu")
                .env("CNB_TARGET_DISTRO_VERSION", "22.04");
            command.env(
                "EXPECTED_EXEC_ENV",
                value
                    .as_deref()
                    .unwrap_or(std::ffi::OsStr::new("production")),
            );
            if let Some(value) = value {
                command.env("CNB_EXEC_ENV", value);
            }
            if let Some(expected_error) = expected_error {
                command.env("EXPECTED_ERROR", expected_error);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("runtime context assertions completed"),
                "{output:?}"
            );
        }
    }
}

#[cfg(test)]
mod api_tests {
    use super::libcnb_runtime;
    use crate::Buildpack;
    use crate::build::{BuildContext, BuildResult};
    use crate::detect::{DetectContext, DetectResult};
    use crate::exit_code;
    use crate::generic::{GenericError, GenericPlatform};
    use std::process::{Command, Output};

    struct TestBuildpack;

    impl Buildpack for TestBuildpack {
        type Platform = GenericPlatform;
        type Metadata = String;
        type Error = GenericError;

        fn detect(&self, _: DetectContext<Self>) -> crate::Result<DetectResult, Self::Error> {
            unreachable!("the API gate test must not reach detect")
        }

        fn build(&self, _: BuildContext<Self>) -> crate::Result<BuildResult, Self::Error> {
            unreachable!("the API gate test must not reach build")
        }
    }

    #[test]
    fn runtime_api_gate_helper() {
        if std::env::var_os("LIBCNB_TEST_RUNTIME_API_GATE").is_some() {
            libcnb_runtime(&TestBuildpack);
        }
    }

    fn run_runtime(api: &str) -> Output {
        let buildpack_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            buildpack_dir.path().join("buildpack.toml"),
            format!(
                r#"api = "{api}"
[buildpack]
id = "libcnb/test"
version = "1.0.0"
[metadata]
invalid = "expected a string, not a table"
"#
            ),
        )
        .unwrap();

        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::api_tests::runtime_api_gate_helper",
                "--nocapture",
            ])
            .env_clear()
            .env("LIBCNB_TEST_RUNTIME_API_GATE", "1")
            .env("CNB_BUILDPACK_DIR", buildpack_dir.path())
            .output()
            .unwrap()
    }

    #[test]
    fn runtime_accepts_api_0_12_before_reading_metadata() {
        let output = run_runtime("0.12");
        let stderr = String::from_utf8(output.stderr).unwrap();
        // The test executable's name is deliberately not detect/build: reaching this
        // error proves that API validation succeeded before full descriptor parsing.
        assert_eq!(
            output.status.code(),
            Some(exit_code::GENERIC_UNEXPECTED_EXECUTABLE_NAME_ERROR),
            "{stderr}"
        );
        assert!(stderr.contains("Expected the name of this executable"));
    }

    #[test]
    fn runtime_rejects_api_0_11_before_reading_metadata() {
        let output = run_runtime("0.11");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            output.status.code(),
            Some(exit_code::GENERIC_CNB_API_VERSION_ERROR),
            "{stderr}"
        );
        assert!(stderr.contains("Cloud Native Buildpack API mismatch"));
        assert!(stderr.contains("only supports CNB API 0.12"));
    }

    #[test]
    fn runtime_rejects_future_api() {
        let output = run_runtime("0.13");
        assert_eq!(
            output.status.code(),
            Some(exit_code::GENERIC_CNB_API_VERSION_ERROR)
        );
    }
}

#[cfg(all(test, feature = "trace"))]
mod tests {
    use super::{BuildArgs, DetectArgs, ExecutionPhase, run_phase};
    use crate::build::{BuildContext, BuildResult, BuildResultBuilder};
    use crate::detect::{DetectContext, DetectResult, DetectResultBuilder};
    use crate::generic::{GenericError, GenericMetadata, GenericPlatform};
    use crate::{Buildpack, Error, LIBCNB_SUPPORTED_BUILDPACK_API, exit_code};
    use libcnb_data::buildpack::{BuildpackVersion, ComponentBuildpackDescriptor};
    use libcnb_data::buildpack_id;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    struct FailingBuildpack;

    impl Buildpack for FailingBuildpack {
        type Platform = GenericPlatform;
        type Metadata = GenericMetadata;
        type Error = GenericError;

        fn detect(&self, _: DetectContext<Self>) -> crate::Result<DetectResult, Self::Error> {
            DetectResultBuilder::pass().build()
        }

        fn build(&self, _: BuildContext<Self>) -> crate::Result<BuildResult, Self::Error> {
            BuildResultBuilder::new().build()
        }

        fn on_error(&self, _: Error<Self::Error>) {
            tracing::error!("on-error-event");
        }
    }

    /// Records the names of events and the span they were emitted in. Like
    /// `tracing_opentelemetry::OpenTelemetryLayer`, events outside of any span are ignored.
    #[derive(Clone, Default)]
    struct SpanEventRecorder(Arc<Mutex<Vec<(String, String)>>>);

    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S>
        for SpanEventRecorder
    {
        fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
            if let Some(span) = ctx.event_span(event) {
                let mut message = String::new();
                event.record(
                    &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        if field.name() == "message" {
                            message = format!("{value:?}");
                        }
                    },
                );
                self.0
                    .lock()
                    .expect("recorder mutex should not be poisoned")
                    .push((span.name().to_string(), message));
            }
        }
    }

    fn descriptor() -> ComponentBuildpackDescriptor<GenericMetadata> {
        ComponentBuildpackDescriptor {
            api: LIBCNB_SUPPORTED_BUILDPACK_API,
            buildpack: crate::data::buildpack::Buildpack {
                id: buildpack_id!("libcnb/test"),
                name: None,
                version: BuildpackVersion::new(1, 0, 0),
                homepage: None,
                clear_env: true,
                description: None,
                keywords: Vec::new(),
                licenses: Vec::new(),
                sbom_formats: HashSet::new(),
                execution_environments: Vec::new(),
            },
            stacks: Vec::new(),
            targets: Vec::new(),
            metadata: GenericMetadata::default(),
        }
    }

    // Both phases fail early here because `CNB_BUILDPACK_DIR` isn't set in unit tests.
    fn assert_on_error_event_in_span(execution_phase: ExecutionPhase, span_name: &str) {
        let recorder = SpanEventRecorder::default();
        let subscriber = tracing_subscriber::registry().with(recorder.clone());

        let exit_code = tracing::subscriber::with_default(subscriber, || {
            run_phase(&FailingBuildpack, descriptor(), execution_phase)
        });

        assert_eq!(exit_code, exit_code::GENERIC_UNSPECIFIED_ERROR);
        assert!(
            recorder
                .0
                .lock()
                .expect("recorder mutex should not be poisoned")
                .contains(&(span_name.to_string(), "on-error-event".to_string())),
            "expected the on_error event to be recorded in the `{span_name}` span"
        );
    }

    #[test]
    fn on_error_runs_within_the_build_span() {
        assert_on_error_event_in_span(
            ExecutionPhase::Build(BuildArgs {
                layers_dir_path: PathBuf::from("layers"),
                platform_dir_path: PathBuf::from("platform"),
                buildpack_plan_path: PathBuf::from("plan.toml"),
            }),
            "libcnb-build",
        );
    }

    #[test]
    fn on_error_runs_within_the_detect_span() {
        assert_on_error_event_in_span(
            ExecutionPhase::Detect(DetectArgs {
                platform_dir_path: PathBuf::from("platform"),
                build_plan_path: PathBuf::from("plan.toml"),
            }),
            "libcnb-detect",
        );
    }
}
