use libcnb::build::{BuildContext, BuildResult, BuildResultBuilder};
use libcnb::data::launch::{LaunchBuilder, ProcessBuilder};
use libcnb::data::{execution_environment, process_type};
use libcnb::detect::{DetectContext, DetectResult, DetectResultBuilder};
use libcnb::generic::{GenericError, GenericMetadata, GenericPlatform};
use libcnb::{Buildpack, buildpack_main};

#[cfg(test)]
use {libcnb_test as _, tempfile as _};

struct TestBuildpack;

impl Buildpack for TestBuildpack {
    type Platform = GenericPlatform;
    type Metadata = GenericMetadata;
    type Error = GenericError;

    fn detect(&self, context: DetectContext<Self>) -> libcnb::Result<DetectResult, Self::Error> {
        if context.execution_environment.as_ref()
            == &std::env::var("CNB_EXEC_ENV").unwrap_or_else(|_| String::from("production"))
        {
            DetectResultBuilder::pass().build()
        } else {
            DetectResultBuilder::fail().build()
        }
    }

    fn build(&self, context: BuildContext<Self>) -> libcnb::Result<BuildResult, Self::Error> {
        println!(
            "build execution environment: {}",
            context.execution_environment
        );
        BuildResultBuilder::new()
            .launch(
                LaunchBuilder::new()
                    .process(
                        ProcessBuilder::new(
                            process_type!("all"),
                            ["/bin/echo", "all environments"],
                        )
                        .default(true)
                        .build(),
                    )
                    .process(
                        ProcessBuilder::new(
                            process_type!("production-only"),
                            ["/bin/echo", "production process"],
                        )
                        .execution_environment(execution_environment!("production"))
                        .build(),
                    )
                    .process(
                        ProcessBuilder::new(
                            process_type!("test-only"),
                            ["/bin/echo", "test process"],
                        )
                        .execution_environment(execution_environment!("test"))
                        .build(),
                    )
                    .process(
                        ProcessBuilder::new(
                            process_type!("custom-only"),
                            ["/bin/echo", "custom process"],
                        )
                        .execution_environment(execution_environment!("custom"))
                        .build(),
                    )
                    .process(
                        ProcessBuilder::new(
                            process_type!("wildcard"),
                            ["/bin/echo", "wildcard process"],
                        )
                        .execution_environment(execution_environment!("*"))
                        .build(),
                    )
                    .build(),
            )
            .build()
    }
}

buildpack_main!(TestBuildpack);
