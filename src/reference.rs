use crate::digest::Digest;
use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::iter::{self, Peekable};
use std::str::{Chars, FromStr};

#[derive(PartialEq, Eq, Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Specifier {
    Digest(Digest),
    Tag(String),
}

impl Specifier {
    pub fn as_string(&self) -> String {
        match self {
            Specifier::Digest(digest) => digest.to_string(),
            Specifier::Tag(tag) => tag.clone(),
        }
    }
}

// An image reference of the form `registry/repository:tag` or `registry/repository@digest`.
//
// The repository name and tag grammar follow the OCI distribution spec; the registry
// host and the reference string format itself are not defined by it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub specifier: Specifier,
}

impl Reference {
    pub fn parse(input: &str) -> anyhow::Result<Self> {
        let mut it = input.chars().peekable();
        let registry = parse_registry(&mut it)?;
        let repository = parse_repository(&mut it)?;
        let tag = parse_tag(&mut it)?;
        let digest = parse_digest(&mut it)?;
        if let Some(&c) = it.peek() {
            bail!("invalid character `{c}` in image reference");
        }

        // The OCI distribution spec requires `<tag-or-digest>` to be either a tag or a
        // digest, so a reference with neither is invalid; no default tag is applied.
        let specifier = match (tag, digest) {
            (_, Some(digest)) => Specifier::Digest(digest),
            (Some(tag), None) => Specifier::Tag(tag),
            (None, None) => bail!("tag or digest is required in image reference"),
        };

        Ok(Self {
            registry,
            repository,
            specifier,
        })
    }
}

impl FromStr for Reference {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.registry, self.repository)?;

        match &self.specifier {
            Specifier::Digest(digest) => {
                write!(formatter, "@{}", digest)
            }
            Specifier::Tag(tag) => {
                write!(formatter, ":{}", tag)
            }
        }
    }
}

// Registry step: host (":" port)?
// The OCI distribution spec does not define the registry host.
fn parse_registry(it: &mut Peekable<Chars<'_>>) -> anyhow::Result<String> {
    let mut registry = String::new();
    if it.next_if_eq(&'[').is_some() {
        registry.push('[');
        registry.extend(iter::from_fn(|| {
            it.next_if(|&c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
        }));
        if it.next_if_eq(&']').is_none() {
            bail!("invalid registry in image reference");
        }
        registry.push(']');
    } else {
        registry.extend(iter::from_fn(|| {
            it.next_if(|&c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        }));
        if registry.is_empty() {
            bail!("registry host is empty in image reference");
        }
    }
    if it.next_if_eq(&':').is_some() {
        registry.push(':');
        registry.extend(iter::from_fn(|| it.next_if(|&c| c.is_ascii_digit())));
        if registry.ends_with(':') {
            bail!("registry port is empty in image reference");
        }
    }
    if it.next_if_eq(&'/').is_none() {
        bail!("expected `/` after registry in image reference");
    }
    Ok(registry)
}

// Repository step: <name> per the OCI distribution spec, parsed component by component:
// component = [a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*, name = component ("/" component)*
fn parse_repository(it: &mut Peekable<Chars<'_>>) -> anyhow::Result<String> {
    let mut repository = String::new();
    let is_alnum = |c: &char| c.is_ascii_lowercase() || c.is_ascii_digit();
    loop {
        if !it.peek().is_some_and(is_alnum) {
            bail!("repository component is empty in image reference");
        }
        loop {
            repository.extend(iter::from_fn(|| it.next_if(is_alnum)));
            match it.peek().copied() {
                Some('.') => {
                    let _ = it.next();
                    repository.push('.');
                }
                Some('_') => {
                    let _ = it.next();
                    repository.push('_');
                    if it.next_if_eq(&'_').is_some() {
                        repository.push('_');
                    }
                }
                Some('-') => repository.extend(iter::from_fn(|| it.next_if_eq(&'-'))),
                _ => break,
            }
            if !it.peek().is_some_and(is_alnum) {
                bail!(
                    "repository separator must be followed by a lowercase letter or digit in image reference"
                );
            }
        }
        if it.next_if_eq(&'/').is_none() {
            break;
        }
        repository.push('/');
    }
    Ok(repository)
}

// Optional tag step: [a-zA-Z0-9_][a-zA-Z0-9._-]{0,127} per the OCI distribution spec.
fn parse_tag(it: &mut Peekable<Chars<'_>>) -> anyhow::Result<Option<String>> {
    if it.next_if_eq(&':').is_none() {
        return Ok(None);
    }
    let mut tag = String::new();
    match it.next_if(|&c| c.is_ascii_alphanumeric() || c == '_') {
        Some(c) => tag.push(c),
        None => bail!("tag must start with a letter, digit, or `_` in image reference"),
    }
    tag.extend(iter::from_fn(|| {
        it.next_if(|&c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }));
    if tag.len() > 128 {
        bail!("tag is longer than 128 characters in image reference");
    }
    Ok(Some(tag))
}

// Optional digest step: @<algorithm>:<hex>.
fn parse_digest(it: &mut Peekable<Chars<'_>>) -> anyhow::Result<Option<Digest>> {
    it.next_if_eq(&'@')
        .map(|_| it.collect::<String>())
        .map(|s| Digest::parse(&s).map_err(Into::into))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::tests::test_digest;

    #[test]
    fn parses_digest_references() {
        let digest = test_digest("image");
        for input in [
            format!("example.com/org/container@{digest}"),
            format!("example.com/org/container:1.2.3@{digest}"),
        ] {
            let image = Reference::parse(&input).unwrap();
            assert_eq!(image.registry, "example.com", "registry in `{input}`");
            assert_eq!(image.repository, "org/container", "repository in `{input}`");
            assert_eq!(
                image.specifier,
                Specifier::Digest(digest.clone()),
                "specifier in `{input}`"
            );
        }
    }

    #[test]
    fn parses_registry_forms() {
        for (input, registry, repository, tag) in [
            (
                "example.com/org/container:1.2.3",
                "example.com",
                "org/container",
                "1.2.3",
            ),
            ("username/image:latest", "username", "image", "latest"),
            (
                "localhost/org/container:latest",
                "localhost",
                "org/container",
                "latest",
            ),
            (
                "localhost:5000/repo:latest",
                "localhost:5000",
                "repo",
                "latest",
            ),
            ("[::1]:5000/repo:1.2.3", "[::1]:5000", "repo", "1.2.3"),
            ("[::1]/repo:latest", "[::1]", "repo", "latest"),
            ("192.168.0.1/repo:latest", "192.168.0.1", "repo", "latest"),
            (
                "127.0.0.1:5000/repo:latest",
                "127.0.0.1:5000",
                "repo",
                "latest",
            ),
            (
                "[2001:db8::1]/repo:latest",
                "[2001:db8::1]",
                "repo",
                "latest",
            ),
            (
                "[::ffff:192.168.0.1]/repo:latest",
                "[::ffff:192.168.0.1]",
                "repo",
                "latest",
            ),
            (
                "[2001:DB8::1]/repo:latest",
                "[2001:DB8::1]",
                "repo",
                "latest",
            ),
            (
                "xn--mnich-kva.example.com/repo:latest",
                "xn--mnich-kva.example.com",
                "repo",
                "latest",
            ),
        ] {
            let image = Reference::parse(input).unwrap();
            assert_eq!(image.registry, registry, "registry in `{input}`");
            assert_eq!(image.repository, repository, "repository in `{input}`");
            assert_eq!(
                image.specifier,
                Specifier::Tag(tag.to_owned()),
                "tag in `{input}`"
            );
        }
    }

    #[test]
    fn rejects_non_adhering_references() {
        for invalid in [
            "image",
            "/repo",
            ":5000/repo",
            "reg.io:/repo",
            "reg.io/",
            "reg.io//repo",
            "reg.io/repo/",
            "reg.io/repo:",
            "reg.io/repo",
            "reg.io/répo",
            "reg.io/repo:täg",
            "reg.io/repo@sha256:éé",
            "reg.io/Org/repo",
            "reg.io/-repo",
            "reg.io/repo-",
            "reg.io/repo..x",
            "reg.io/repo_-x",
            "reg.io/repo___x",
            "reg.io/repo:.tag",
            "reg.io/repo:-tag",
            "reg.io/repo:tag/with/slash",
            "reg.io/re po",
            "re g.io/repo",
            "reg.io:abc/repo",
            "münich.example.com/org/container",
            "例え.jp/org/container",
        ] {
            assert!(
                Reference::parse(invalid).is_err(),
                "should reject `{}`",
                invalid
            );
        }
    }

    #[test]
    fn parses_repository_separators() {
        for (input, repository) in [
            ("reg.io/repo:tag", "repo"),
            ("reg.io/re.po:tag", "re.po"),
            ("reg.io/re_po:tag", "re_po"),
            ("reg.io/re__po:tag", "re__po"),
            ("reg.io/re-po:tag", "re-po"),
            ("reg.io/re--po:tag", "re--po"),
            ("reg.io/a/b/c:tag", "a/b/c"),
            ("reg.io/123/abc:tag", "123/abc"),
        ] {
            let image = Reference::parse(input).unwrap();
            assert_eq!(image.repository, repository, "repository in `{input}`");
        }
    }

    #[test]
    fn parses_tag_forms() {
        for (input, tag) in [
            ("reg.io/repo:tag", "tag"),
            ("reg.io/repo:_tag", "_tag"),
            ("reg.io/repo:Tag.1-2_3", "Tag.1-2_3"),
        ] {
            let image = Reference::parse(input).unwrap();
            assert_eq!(
                image.specifier,
                Specifier::Tag(tag.to_owned()),
                "tag in `{input}`"
            );
        }
        let longest = "a".repeat(128);
        let image = Reference::parse(&format!("reg.io/repo:{longest}")).unwrap();
        assert_eq!(image.specifier, Specifier::Tag(longest));
        let overlong = "a".repeat(129);
        assert!(Reference::parse(&format!("reg.io/repo:{overlong}")).is_err());
    }

    #[test]
    fn formats_tag_reference() {
        let image = Reference::parse("example.com/org/container:1.2.3").unwrap();
        assert_eq!(image.to_string(), "example.com/org/container:1.2.3");
    }

    #[test]
    fn formats_only_keeps_digest() {
        let digest = test_digest("image");
        let image =
            Reference::parse(&format!("example.com/org/container:1.2.3@{}", digest)).unwrap();
        assert_eq!(
            image.to_string(),
            format!("example.com/org/container@{}", digest)
        );
    }
}
