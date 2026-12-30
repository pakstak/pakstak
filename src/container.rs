use std::fmt;
use std::str::FromStr;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContainerName(String);

impl ContainerName {
    pub fn parse(s: &str) -> Result<Self, ContainerNameError> {
        if s.is_empty() {
            return Err(ContainerNameError::Empty);
        }
        if s == "." || s == ".." {
            return Err(ContainerNameError::Reserved(s.to_string()));
        }
        if !s
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(ContainerNameError::InvalidCharacters(s.to_string()));
        }
        if !s
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(ContainerNameError::MustStartWithAlphanumeric(s.to_string()));
        }

        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ContainerName {
    type Err = ContainerNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ContainerName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Error)]
pub enum ContainerNameError {
    #[error("container name cannot be empty")]
    Empty,
    #[error("container name `{0}` is not allowed")]
    Reserved(String),
    #[error(
        "container name `{0}` contains invalid characters; use only ASCII letters, numbers, dots, underscores, and dashes"
    )]
    InvalidCharacters(String),
    #[error("container name `{0}` must start with an ASCII letter or number")]
    MustStartWithAlphanumeric(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_names() {
        for valid in ["a", "test", "my-container", "my_container", "v1.2", "0"] {
            let name = ContainerName::parse(valid).unwrap();
            assert_eq!(name.as_str(), valid);
            assert_eq!(name.to_string(), valid);
        }
    }

    #[test]
    fn rejects_invalid_names() {
        for invalid in [
            "",
            ".",
            "..",
            "../outside",
            "/tmp/outside",
            "a/b",
            ".hidden",
            "-leading-dash",
            "with space",
        ] {
            assert!(
                ContainerName::parse(invalid).is_err(),
                "should reject `{}`",
                invalid
            );
        }
    }
}
