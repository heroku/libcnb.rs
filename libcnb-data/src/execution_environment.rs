//! Execution environment names and selectors from Buildpack API 0.12.

use crate::newtypes::libcnb_newtype;

libcnb_newtype!(
    execution_environment::self,
    /// Constructs a validated [`ExecutionEnvironment`] from a string literal.
    ///
    /// ```
    /// use libcnb_data::execution_environment;
    /// let environment = execution_environment!("test");
    /// assert_eq!(environment.as_ref(), "test");
    /// ```
    ///
    /// ```compile_fail
    /// libcnb_data::execution_environment!("invalid/name");
    /// ```
    ///
    /// ```compile_fail
    /// libcnb_data::execution_environment!("");
    /// ```
    ///
    /// ```compile_fail
    /// libcnb_data::execution_environment!("test environment");
    /// ```
    execution_environment,
    /// A non-empty execution environment name, which must not contain `/` or ASCII whitespace.
    ///
    /// Standard names such as `production`, `development`, and `test` are not a closed enum.
    /// Custom names and Unicode are supported. In descriptor and process selector lists,
    /// `*` matches all execution environments.
    ///
    /// Use the [`execution_environment`](crate::execution_environment!) macro for string literals
    /// and [`str::parse`] for dynamic strings.
    ExecutionEnvironment,
    ExecutionEnvironmentError,
    r"\A[^/[:space:]]+\z"
);

impl Default for ExecutionEnvironment {
    fn default() -> Self {
        Self(String::from("production"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_test::{Token, assert_de_tokens, assert_de_tokens_error, assert_ser_tokens};

    #[test]
    fn parsing_valid() {
        for name in ["production", "development", "test", "custom", "日本語", "*"] {
            let environment = name.parse::<ExecutionEnvironment>().unwrap();
            assert_eq!(environment.as_ref(), name);
        }
    }

    #[test]
    fn parsing_invalid() {
        for name in [
            "a/b",
            "",
            " ",
            "\n",
            " \n",
            "\t",
            "\r",
            "\x0B",
            "\x0C",
            "test environment",
            " test",
            "test\n",
        ] {
            assert_eq!(
                name.parse::<ExecutionEnvironment>(),
                Err(ExecutionEnvironmentError::InvalidValue(name.to_string()))
            );
        }
    }

    #[test]
    fn serde() {
        for name in ["production", "test", "custom", "日本語", "*"] {
            let environment = name.parse::<ExecutionEnvironment>().unwrap();
            assert_de_tokens(&environment, &[Token::Str(name)]);
            assert_ser_tokens(
                &environment,
                &[
                    Token::NewtypeStruct {
                        name: "ExecutionEnvironment",
                    },
                    Token::Str(name),
                ],
            );
        }
        assert_de_tokens_error::<ExecutionEnvironment>(&[Token::Str("/")], "Invalid Value: /");
        assert_de_tokens_error::<ExecutionEnvironment>(&[Token::Str("")], "Invalid Value: ");
        assert_de_tokens_error::<ExecutionEnvironment>(&[Token::Str(" ")], "Invalid Value:  ");
    }

    #[test]
    fn literal_and_default() {
        assert_eq!(
            ExecutionEnvironment::default(),
            execution_environment!("production")
        );
        assert_eq!(execution_environment!("*").as_ref(), "*");
        assert_eq!(execution_environment!("日本語").as_ref(), "日本語");
    }
}
