//! What the block resolver knows about the language of a file.

use std::path::Path;

/// Languages that differ in how a block starts and ends, or in what hides a brace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Language {
    Markdown,
    Python,
    Yaml,
    Rust,
    JavaScript,
    Go,
    /// C, C++, Objective-C, shaders and others that use the C preprocessor.
    CFamily,
    CSharp,
    Java,
    Kotlin,
    Swift,
    Php,
    Css,
    /// SCSS and Less.
    Scss,
    Zig,
    /// Shell, Ruby, Perl, Terraform, TOML and others whose comments start with `#`.
    HashComments,
    /// Everything else, read as if it were similar to C.
    Other,
}

impl Language {
    pub(super) fn of_path(path: &str) -> Self {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);
        match extension.as_deref() {
            Some("md" | "markdown" | "mdx") => Self::Markdown,
            Some("py" | "pyi" | "pyw" | "nim" | "coffee") => Self::Python,
            Some("yml" | "yaml") => Self::Yaml,
            Some("rs") => Self::Rust,
            Some(
                "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte",
            ) => Self::JavaScript,
            Some("go") => Self::Go,
            Some(
                "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hh" | "hpp" | "hxx" | "h++" | "inl"
                | "ipp" | "tpp" | "txx" | "tcc" | "ixx" | "cppm" | "ino" | "m" | "mm" | "cl" | "cu"
                | "cuh" | "metal" | "glsl" | "vert" | "frag" | "geom" | "tesc" | "tese" | "comp"
                | "hlsl" | "hlsli" | "fx" | "fxh" | "cginc" | "usf" | "ush" | "dts" | "dtsi",
            ) => Self::CFamily,
            Some("cs") => Self::CSharp,
            Some("java" | "groovy" | "gradle") => Self::Java,
            Some("kt" | "kts" | "scala" | "dart") => Self::Kotlin,
            Some("swift") => Self::Swift,
            Some("php") => Self::Php,
            Some("css") => Self::Css,
            Some("scss" | "less") => Self::Scss,
            Some("zig") => Self::Zig,
            Some(
                "sh" | "bash" | "zsh" | "ksh" | "fish" | "rb" | "pl" | "pm" | "tf" | "tfvars"
                | "hcl" | "toml" | "nix" | "ex" | "exs" | "ps1" | "psm1" | "awk" | "mk" | "cmake"
                | "conf" | "graphql" | "gql" | "r" | "jl",
            ) => Self::HashComments,
            _ => Self::Other,
        }
    }

    /// Whether every statement without a block ends with `;`, so that a line without one goes on.
    pub(super) const fn ends_statements_with_semicolon(self) -> bool {
        matches!(
            self,
            Self::Rust
                | Self::CFamily
                | Self::CSharp
                | Self::Java
                | Self::Php
                | Self::Css
                | Self::Scss
                | Self::Zig
        )
    }

    /// Unknown files are left out, because `#` starts a selector or a comment in many of them.
    pub(super) const fn has_preprocessor(self) -> bool {
        matches!(self, Self::CFamily | Self::CSharp)
    }

    pub(super) const fn has_slash_comments(self) -> bool {
        !matches!(self, Self::Css | Self::HashComments)
    }

    pub(super) const fn has_hash_comments(self) -> bool {
        matches!(self, Self::HashComments | Self::Php)
    }

    pub(super) const fn has_nested_comments(self) -> bool {
        matches!(self, Self::Rust | Self::Kotlin | Self::Swift)
    }

    pub(super) const fn has_triple_quotes(self) -> bool {
        matches!(self, Self::CSharp | Self::Java | Self::Kotlin | Self::Swift)
    }
}
