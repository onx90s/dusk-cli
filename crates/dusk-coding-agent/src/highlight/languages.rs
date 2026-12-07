//! Language names and aliases (highlight.js spelling) resolved to syntect syntaxes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use syntect::parsing::{SyntaxReference, SyntaxSet};

/// Idle lifetime after which the bundled syntax definitions can be evicted to reclaim RAM.
const SYNTAX_CACHE_TTL: Duration = Duration::from_secs(120);

struct CachedSyntaxSet {
    set: Arc<SyntaxSet>,
    last_used: Instant,
}

/// The bundled syntax definitions (syntect defaults plus the two-face extras, fancy-regex compatible),
/// cached on demand and evictable when idle or after compaction.
static SYNTAX_CACHE: Mutex<Option<CachedSyntaxSet>> = Mutex::new(None);

pub(crate) fn syntax_set() -> Arc<SyntaxSet> {
    {
        let mut cache = SYNTAX_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.as_mut() {
            entry.last_used = Instant::now();
            return Arc::clone(&entry.set);
        }
    }
    let loaded = Arc::new(two_face::syntax::extra_newlines());
    let mut cache = SYNTAX_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = cache.get_or_insert_with(|| CachedSyntaxSet { set: loaded, last_used: Instant::now() });
    entry.last_used = Instant::now();
    Arc::clone(&entry.set)
}

/// Drop the cached syntax definitions so the allocator can return their memory to the OS.
/// They reload transparently on the next highlight call. Returns `true` if a cache was evicted.
pub fn evict_syntax_set() -> bool {
    SYNTAX_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take().is_some()
}

/// Drop the cached syntax definitions if they have not been used for [`SYNTAX_CACHE_TTL`].
pub fn evict_syntax_set_if_idle() -> bool {
    let mut cache = SYNTAX_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.as_ref().is_some_and(|entry| entry.last_used.elapsed() >= SYNTAX_CACHE_TTL) {
        *cache = None;
        return true;
    }
    false
}

#[cfg(test)]
pub(crate) fn is_syntax_set_loaded() -> bool {
    SYNTAX_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some()
}

/// highlight.js language names and aliases, and the syntect syntax that highlights them.
const ALIASES: &[(&str, &str)] = &[
    ("actionscript", "ActionScript"),
    ("as", "ActionScript"),
    ("ada", "Ada"),
    ("apache", "Apache Conf"),
    ("apacheconf", "Apache Conf"),
    ("applescript", "AppleScript"),
    ("osascript", "AppleScript"),
    ("asciidoc", "AsciiDoc (Asciidoctor)"),
    ("adoc", "AsciiDoc (Asciidoctor)"),
    ("awk", "AWK"),
    ("bash", "Bourne Again Shell (bash)"),
    ("sh", "Bourne Again Shell (bash)"),
    ("zsh", "Bourne Again Shell (bash)"),
    ("shell", "Bourne Again Shell (bash)"),
    ("console", "Bourne Again Shell (bash)"),
    ("c", "C"),
    ("h", "C"),
    ("clojure", "Clojure"),
    ("clj", "Clojure"),
    ("edn", "Clojure"),
    ("cmake", "CMake"),
    ("cmake.in", "CMake"),
    ("coffeescript", "CoffeeScript"),
    ("coffee", "CoffeeScript"),
    ("cson", "CoffeeScript"),
    ("iced", "CoffeeScript"),
    ("cpp", "C++"),
    ("cc", "C++"),
    ("c++", "C++"),
    ("h++", "C++"),
    ("hpp", "C++"),
    ("hh", "C++"),
    ("hxx", "C++"),
    ("cxx", "C++"),
    ("crystal", "Crystal"),
    ("cr", "Crystal"),
    ("csharp", "C#"),
    ("cs", "C#"),
    ("c#", "C#"),
    ("css", "CSS"),
    ("d", "D"),
    ("dart", "Dart"),
    ("delphi", "Pascal"),
    ("pascal", "Pascal"),
    ("pas", "Pascal"),
    ("dpr", "Pascal"),
    ("diff", "Diff"),
    ("patch", "Diff"),
    ("django", "Jinja2"),
    ("jinja", "Jinja2"),
    ("dockerfile", "Dockerfile"),
    ("docker", "Dockerfile"),
    ("dos", "Batch File"),
    ("bat", "Batch File"),
    ("cmd", "Batch File"),
    ("elixir", "Elixir"),
    ("ex", "Elixir"),
    ("exs", "Elixir"),
    ("elm", "Elm"),
    ("erb", "HTML (Rails)"),
    ("erlang", "Erlang"),
    ("erl", "Erlang"),
    ("fortran", "Fortran (Modern)"),
    ("f90", "Fortran (Modern)"),
    ("f95", "Fortran (Modern)"),
    ("fsharp", "F#"),
    ("fs", "F#"),
    ("f#", "F#"),
    ("fish", "Fish"),
    ("glsl", "GLSL"),
    ("go", "Go"),
    ("golang", "Go"),
    ("gradle", "Groovy"),
    ("groovy", "Groovy"),
    ("graphql", "GraphQL"),
    ("gql", "GraphQL"),
    ("haml", "Ruby Haml"),
    ("haskell", "Haskell"),
    ("hs", "Haskell"),
    ("hcl", "Terraform"),
    ("terraform", "Terraform"),
    ("tf", "Terraform"),
    ("html", "HTML"),
    ("xhtml", "HTML"),
    ("http", "HTTP Request and Response"),
    ("https", "HTTP Request and Response"),
    ("ini", "INI"),
    ("toml", "TOML"),
    ("java", "Java"),
    ("jsp", "Java Server Page (JSP)"),
    ("javascript", "JavaScript"),
    ("js", "JavaScript"),
    ("jsx", "JavaScript"),
    ("mjs", "JavaScript"),
    ("cjs", "JavaScript"),
    ("json", "JSON"),
    ("jsonc", "JSON"),
    ("json5", "JSON"),
    ("julia", "Julia"),
    ("jl", "Julia"),
    ("kotlin", "Kotlin"),
    ("kt", "Kotlin"),
    ("kts", "Kotlin"),
    ("latex", "LaTeX"),
    ("tex", "LaTeX"),
    ("less", "Less"),
    ("lisp", "Lisp"),
    ("scheme", "Lisp"),
    ("livescript", "LiveScript"),
    ("ls", "LiveScript"),
    ("llvm", "LLVM"),
    ("lua", "Lua"),
    ("pluto", "Lua"),
    ("makefile", "Makefile"),
    ("mk", "Makefile"),
    ("mak", "Makefile"),
    ("make", "Makefile"),
    ("markdown", "Markdown"),
    ("md", "Markdown"),
    ("mkdown", "Markdown"),
    ("mkd", "Markdown"),
    ("matlab", "MATLAB"),
    ("nginx", "nginx"),
    ("nginxconf", "nginx"),
    ("nim", "Nim"),
    ("nix", "Nix"),
    ("nixos", "Nix"),
    ("nsis", "NSIS"),
    ("objectivec", "Objective-C"),
    ("objc", "Objective-C"),
    ("obj-c", "Objective-C"),
    ("mm", "Objective-C++"),
    ("obj-c++", "Objective-C++"),
    ("objective-c++", "Objective-C++"),
    ("ocaml", "OCaml"),
    ("ml", "OCaml"),
    ("perl", "Perl"),
    ("pl", "Perl"),
    ("pm", "Perl"),
    ("php", "PHP"),
    ("php3", "PHP"),
    ("php4", "PHP"),
    ("php5", "PHP"),
    ("php6", "PHP"),
    ("php7", "PHP"),
    ("php8", "PHP"),
    ("plaintext", "Plain Text"),
    ("text", "Plain Text"),
    ("txt", "Plain Text"),
    ("properties", "Java Properties"),
    ("protobuf", "Protocol Buffer"),
    ("proto", "Protocol Buffer"),
    ("puppet", "Puppet"),
    ("pp", "Puppet"),
    ("python", "Python"),
    ("py", "Python"),
    ("gyp", "Python"),
    ("ipython", "Python"),
    ("qml", "QML"),
    ("qt", "QML"),
    ("r", "R"),
    ("ruby", "Ruby"),
    ("rb", "Ruby"),
    ("gemspec", "Ruby"),
    ("podspec", "Ruby"),
    ("thor", "Ruby"),
    ("irb", "Ruby"),
    ("rust", "Rust"),
    ("rs", "Rust"),
    ("scala", "Scala"),
    ("scss", "SCSS"),
    ("sml", "SML"),
    ("sql", "SQL"),
    ("mysql", "SQL"),
    ("pgsql", "SQL"),
    ("postgres", "SQL"),
    ("postgresql", "SQL"),
    ("stylus", "Stylus"),
    ("styl", "Stylus"),
    ("swift", "Swift"),
    ("tcl", "Tcl"),
    ("tk", "Tcl"),
    ("typescript", "TypeScript"),
    ("ts", "TypeScript"),
    ("mts", "TypeScript"),
    ("cts", "TypeScript"),
    ("tsx", "TypeScriptReact"),
    ("verilog", "Verilog"),
    ("v", "Verilog"),
    ("sv", "SystemVerilog"),
    ("svh", "SystemVerilog"),
    ("vhdl", "VHDL"),
    ("vim", "VimL"),
    ("x86asm", "x86_64 Assembly"),
    ("xml", "XML"),
    ("rss", "XML"),
    ("atom", "XML"),
    ("xjb", "XML"),
    ("xsd", "XML"),
    ("xsl", "XML"),
    ("plist", "XML"),
    ("wsf", "XML"),
    ("svg", "XML"),
    ("yaml", "YAML"),
    ("yml", "YAML"),
    ("zig", "Zig"),
];

/// The syntect syntax name for a language name or alias, matched case-insensitively,
/// without loading [`SYNTAX_CACHE`].
pub(crate) fn lookup_syntax_name(language: &str) -> Option<&'static str> {
    let lower = language.trim().to_ascii_lowercase();
    ALIASES.iter().find(|(alias, _)| *alias == lower).map(|(_, name)| *name)
}

/// The syntax for a language name or alias inside `set`, matched case-insensitively.
pub(crate) fn resolve_syntax<'a>(set: &'a SyntaxSet, language: &str) -> Option<&'a SyntaxReference> {
    let name = lookup_syntax_name(language)?;
    set.find_syntax_by_name(name)
}

/// Every language name and alias that [`resolve_syntax`] accepts.
pub fn supported_languages() -> Vec<&'static str> {
    ALIASES.iter().map(|(alias, _)| *alias).collect()
}

#[cfg(test)]
pub(crate) fn all_aliases() -> &'static [(&'static str, &'static str)] {
    ALIASES
}
