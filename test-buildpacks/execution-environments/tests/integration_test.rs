//! Requires pack 0.40+, lifecycle 0.21+, and Platform API 0.15.
#![allow(unused_crate_dependencies)]

use libcnb::data::execution_environment;
use libcnb_test::{
    BuildConfig, ContainerConfig, PackResult, TestContext, TestRunner, assert_contains,
    assert_empty,
};

fn assert_build_environment(context: &TestContext<'_>, environment: &str) {
    assert_contains!(
        context.pack_stdout,
        &format!("build execution environment: {environment}")
    );
}

fn assert_process(
    context: &TestContext<'_>,
    process: &str,
    environment: Option<&str>,
    expected: &str,
) {
    let mut config = ContainerConfig::new();
    config.entrypoint(process);
    if let Some(environment) = environment {
        config.env("CNB_EXEC_ENV", environment);
    }
    context.start_container(config, |container| {
        let logs = container.logs_wait();
        assert_eq!(logs.stdout, format!("{expected}\n"));
        assert_empty!(logs.stderr);
    });
}

fn assert_process_rejected(context: &TestContext<'_>, process: &str, environment: &str) {
    context.start_container(
        ContainerConfig::new()
            .entrypoint(process)
            .env("CNB_EXEC_ENV", environment),
        |container| {
            let logs = container.logs_wait();
            assert_contains!(
                logs.stdout,
                &format!("process type {process} was not found")
            );
            assert_empty!(logs.stderr);
        },
    );
}

#[test]
#[ignore = "integration test"]
fn execution_environments() {
    let app = tempfile::tempdir().unwrap();
    let mut config = BuildConfig::new("heroku/builder:22", app.path());
    TestRunner::default().build(config.clone(), |context| {
        assert_build_environment(&context, "production");
        assert_process(&context, "all", None, "all environments");
        assert_process(&context, "all", Some("custom"), "all environments");
        assert_process(&context, "production-only", None, "production process");
        assert_process(&context, "test-only", Some("test"), "test process");
        assert_process(&context, "custom-only", Some("custom"), "custom process");
        assert_process(&context, "wildcard", Some("custom"), "wildcard process");
        assert_process_rejected(&context, "production-only", "test");
        assert_process_rejected(&context, "test-only", "production");
        assert_process_rejected(&context, "custom-only", "production");
        config.execution_environment(execution_environment!("test"));
        context.rebuild(config.clone(), |context| {
            assert_build_environment(&context, "test");
            assert_process(&context, "test-only", Some("test"), "test process");
            config.execution_environment(execution_environment!("custom"));
            context.rebuild(&config, |context| {
                assert_build_environment(&context, "custom");
                assert_process(&context, "custom-only", Some("custom"), "custom process");
            });
        });
    });
}

#[test]
#[ignore = "integration test"]
fn unsupported_execution_environment() {
    let app = tempfile::tempdir().unwrap();
    TestRunner::default().build(
        BuildConfig::new("heroku/builder:22", app.path())
            .execution_environment(execution_environment!("unsupported"))
            .expected_pack_result(PackResult::Failure),
        |context| {
            assert_contains!(context.pack_stdout, "No buildpack groups passed detection");
        },
    );
}
