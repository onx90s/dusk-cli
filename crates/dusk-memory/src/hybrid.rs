//! Lightweight zero-dependency hybrid semantic vector encoder (PT/EN stems, subword n-grams,
//! bigrams, and bilingual software/assistant concept clusters) fused with FTS5 via RRF.

pub(super) const VECTOR_DIM: usize = 256;

/// Embed text into an L2-normalized dense vector for cosine similarity scoring.
pub(super) fn embed(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0_f32; VECTOR_DIM];
    let mut tokens = Vec::with_capacity(96);
    extract_tokens(text, &mut tokens);
    if tokens.is_empty() {
        return vec;
    }

    let mut concepts_seen = Vec::<usize>::new();
    let mut prev_stem: Option<String> = None;

    for token in &tokens {
        let stem = stem_token(token);

        // 1. Exact folded token (strongest lexical-vector signal).
        add_feature(&mut vec, b"tok:", token.as_bytes(), 1.35);

        // 2. Stemmed token (matches PT/EN inflections like otimização <-> otimizar).
        if stem != *token && stem.len() >= 3 {
            add_feature(&mut vec, b"stm:", stem.as_bytes(), 1.25);
        }

        // 3. FastText-style character 3-grams and 4-grams (handles typos, cognates, compounds).
        add_char_ngrams(&mut vec, token, 3, 0.42);
        if token.len() >= 5 {
            add_char_ngrams(&mut vec, token, 4, 0.34);
        }

        // 4. Stem bigrams (captures multi-word phrases like "default model", "memory host").
        if let Some(prev) = &prev_stem {
            let mut bigram = String::with_capacity(prev.len() + stem.len() + 1);
            bigram.push_str(prev);
            bigram.push('_');
            bigram.push_str(&stem);
            add_feature(&mut vec, b"bi:", bigram.as_bytes(), 0.70);
        }
        prev_stem = Some(stem.clone());

        // 5. Bilingual PT<->EN semantic concept clusters (cross-word conceptual recall).
        for (cluster_idx, (_, prefixes)) in CONCEPTS.iter().enumerate() {
            if prefixes.iter().any(|prefix| matches_concept(token, &stem, prefix)) {
                let weight = if concepts_seen.contains(&cluster_idx) { 0.45 } else { 1.65 };
                if !concepts_seen.contains(&cluster_idx) {
                    concepts_seen.push(cluster_idx);
                }
                add_concept(&mut vec, cluster_idx, weight);
            }
        }
    }

    normalize(&mut vec);
    vec
}

/// Serialize a vector as little-endian f32 bytes for compact SQLite BLOB storage.
pub(super) fn encode_vector(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &value in vec {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Zero-allocation cosine similarity (dot product of L2-normalized vectors) directly from a BLOB.
pub(super) fn decode_dot(blob: &[u8], query: &[f32]) -> f32 {
    if blob.len() != query.len() * 4 {
        return 0.0;
    }
    let mut acc = 0.0_f32;
    for (chunk, &q) in blob.chunks_exact(4).zip(query.iter()) {
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        acc += v * q;
    }
    acc
}

/// Fold diacritics to ASCII lowercase so Portuguese and English text share one feature space.
pub(super) fn fold_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let mapped = match ch {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
            'ç' | 'Ç' => 'c',
            'ñ' | 'Ñ' => 'n',
            'ý' | 'ÿ' | 'Ý' => 'y',
            other => other.to_ascii_lowercase(),
        };
        out.push(mapped);
    }
    out
}

fn extract_tokens(text: &str, out: &mut Vec<String>) {
    // Bound scanned bytes so large summaries remain sub-millisecond.
    let bounded = &text[..text.floor_char_boundary(8192)];
    let mut raw = String::new();
    let flush = |segment: &str, out: &mut Vec<String>| {
        if segment.is_empty() || out.len() >= 256 {
            return;
        }
        let folded = fold_ascii(segment);
        if is_usable_token(&folded) {
            out.push(folded);
        }
    };

    for ch in bounded.chars() {
        if ch.is_alphanumeric() {
            // Split camelCase boundaries (e.g., persistCurrentModel -> persist, current, model).
            if ch.is_uppercase() && raw.chars().last().is_some_and(|prev| prev.is_lowercase() || prev.is_ascii_digit())
            {
                flush(&raw, out);
                raw.clear();
            }
            raw.push(ch);
        } else if !raw.is_empty() {
            flush(&raw, out);
            raw.clear();
        }
    }
    if !raw.is_empty() {
        flush(&raw, out);
    }
}

fn is_usable_token(token: &str) -> bool {
    if token.len() > 64 {
        return false;
    }
    if token.len() < 3 {
        // Keep short technical tokens like "3d", "v2", "ai", "db", "ui", "os", "pt", "en".
        let alpha_digit = token.len() == 2
            && token.bytes().any(|b| b.is_ascii_digit())
            && token.bytes().any(|b| b.is_ascii_alphabetic());
        if !alpha_digit && !matches!(token, "ai" | "db" | "ui" | "os" | "io" | "id" | "pr" | "ci" | "cd" | "go" | "rs")
        {
            return false;
        }
    }
    !STOPWORDS.contains(&token)
}

/// Lightweight Portuguese + English stemmer so inflected forms map to the same stem.
pub(super) fn stem_token(token: &str) -> String {
    const SUFFIXES: &[&str] = &[
        "amentos", "imentos", "amento", "imento", "acoes", "icoes", "acao", "icao", "icoes", "idades", "idade",
        "mente", "acoes", "ando", "endo", "indo", "ados", "idos", "adas", "idas", "avel", "ivel", "ista", "ismo",
        "ation", "ition", "ments", "ment", "ings", "ness", "able", "ible", "ized", "izing", "izer", "tion", "sion",
        "ing", "ies", "ied", "ado", "ido", "ada", "ida", "oes", "aes", "ais", "eis", "ois", "ens", "res", "ar", "er",
        "ir", "ed", "es", "os", "as", "s",
    ];
    for suffix in SUFFIXES {
        if let Some(stem) = token.strip_suffix(suffix)
            && stem.len() >= 4
        {
            return stem.to_owned();
        }
    }
    token.to_owned()
}

fn add_char_ngrams(vec: &mut [f32], token: &str, n: usize, weight: f32) {
    let bytes = token.as_bytes();
    if bytes.len() < n {
        return;
    }
    let mut padded = Vec::with_capacity(bytes.len() + 2);
    padded.push(b'^');
    padded.extend_from_slice(bytes);
    padded.push(b'$');
    for window in padded.windows(n).take(16) {
        add_feature(vec, b"ng:", window, weight);
    }
}

fn add_feature(vec: &mut [f32], namespace: &[u8], value: &[u8], weight: f32) {
    let h1 = fnv1a(namespace, value, 0xcbf29ce484222325);
    let h2 = fnv1a(namespace, value, 0x84222325cbf29ce4);
    let idx1 = (h1 as usize) % VECTOR_DIM;
    let idx2 = (h2 as usize) % VECTOR_DIM;
    let sign1 = if (h1 >> 63) == 0 { 1.0 } else { -1.0 };
    let sign2 = if (h2 >> 63) == 0 { 1.0 } else { -1.0 };
    vec[idx1] += sign1 * weight;
    vec[idx2] += sign2 * (weight * 0.5);
}

fn add_concept(vec: &mut [f32], cluster_idx: usize, weight: f32) {
    // Spread each concept cleanly across 4 deterministic orthogonal-ish coordinates.
    let name = CONCEPTS[cluster_idx].0.as_bytes();
    for salt in 0_u64..4 {
        let h = fnv1a(b"cpt:", name, 0x9e3779b97f4a7c15_u64.wrapping_mul(salt + 1));
        let idx = (h as usize) % VECTOR_DIM;
        let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
        vec[idx] += sign * weight;
    }
}

fn matches_concept(token: &str, stem: &str, prefix: &str) -> bool {
    if prefix.len() <= 3 {
        token == prefix || stem == prefix
    } else {
        token.starts_with(prefix) || stem.starts_with(prefix)
    }
}

fn fnv1a(prefix: &[u8], data: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for &b in prefix.iter().chain(data.iter()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn normalize(vec: &mut [f32]) {
    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-6 {
        let inv = 1.0 / norm;
        for v in vec.iter_mut() {
            *v *= inv;
        }
    }
}

const STOPWORDS: &[&str] = &[
    "que", "como", "qual", "quais", "sobre", "para", "pelo", "pela", "pelos", "pelas", "com", "sem", "uma", "uns",
    "umas", "isso", "isto", "esse", "essa", "este", "esta", "aqui", "ali", "onde", "quando", "porque", "por", "mas",
    "mais", "muito", "muita", "tambem", "ainda", "agora", "depois", "antes", "entao", "voce", "voces", "meu", "minha",
    "seu", "sua", "nos", "eles", "elas", "foi", "era", "sao", "esta", "estao", "estar", "ter", "tem", "tinha", "fazer",
    "feito", "pode", "quero", "vamos", "the", "and", "for", "with", "that", "this", "from", "into", "about", "what",
    "when", "where", "which", "who", "how", "why", "can", "could", "would", "should", "will", "have", "has", "had",
    "are", "was", "were", "been", "being", "not", "but", "all", "any", "some", "just", "only", "very", "also", "then",
    "than", "you", "your", "our", "their", "they", "them", "its", "let", "lets", "please", "make", "create", "criar",
    "crie", "fale", "diga",
];

const CONCEPTS: &[(&str, &[&str])] = &[
    (
        "auth",
        &[
            "login", "signin", "oauth", "auth", "autentic", "token", "credenc", "senha", "password", "conta",
            "account", "expir", "refresh", "hmac", "jwt", "apikey", "bearer",
        ],
    ),
    (
        "memory",
        &[
            "memor", "lembr", "recall", "record", "esquec", "forget", "nota", "note", "salv", "save", "grav",
            "persist", "obsidian", "historic", "history",
        ],
    ),
    (
        "delete",
        &["apag", "delet", "remov", "exclu", "limp", "clean", "clear", "esquec", "forget", "reset", "revert", "undo"],
    ),
    ("update", &["atualiz", "updat", "edit", "alter", "modif", "mudanc", "chang", "troc", "ajust", "renom", "renam"]),
    (
        "perf",
        &[
            "veloc", "speed", "rapid", "fast", "lent", "slow", "otimiz", "optimiz", "perform", "cach", "latenc", "ram",
            "leve", "light", "compact", "bench", "tempo",
        ],
    ),
    (
        "build",
        &["build", "compil", "releas", "binar", "cargo", "rust", "crate", "depend", "deploy", "instal", "packag"],
    ),
    (
        "bug",
        &[
            "bug", "erro", "error", "falh", "fail", "crash", "trav", "panic", "quebr", "broken", "fix", "corrig",
            "debug", "depur", "issue", "problem",
        ],
    ),
    (
        "model",
        &[
            "model", "llm", "provider", "claude", "gemini", "gpt", "deepseek", "antigrav", "think", "raciocin",
            "padrao", "default", "selet", "select",
        ],
    ),
    (
        "ui",
        &[
            "tela",
            "screen",
            "ui",
            "tui",
            "interfac",
            "menu",
            "comand",
            "command",
            "atalh",
            "tecl",
            "autocomplet",
            "tema",
            "theme",
            "cor",
            "color",
            "render",
            "chat",
            "ocult",
            "hid",
            "slash",
        ],
    ),
    (
        "browser",
        &[
            "navegad",
            "browser",
            "obscura",
            "chrom",
            "firefox",
            "cdp",
            "web",
            "pagin",
            "page",
            "aba",
            "tab",
            "scrap",
            "playwright",
            "puppet",
        ],
    ),
    (
        "search",
        &[
            "busc", "search", "pesquis", "procur", "encontr", "ach", "find", "grep", "query", "consult", "hibrid",
            "hybrid", "semant", "vetor", "vector", "embed", "rank", "fts", "bm25",
        ],
    ),
    (
        "code",
        &[
            "codig",
            "code",
            "arquiv",
            "file",
            "func",
            "struct",
            "class",
            "simbol",
            "symbol",
            "arquitet",
            "architect",
            "refactor",
            "modul",
            "snapshot",
            "font",
            "source",
            "script",
        ],
    ),
    ("test", &["test", "verif", "valid", "clippy", "lint", "fmt", "check", "integrac", "unit", "assert"]),
    (
        "user",
        &["usuar", "user", "perfil", "profil", "prefer", "nome", "name", "pessoal", "personal", "global", "idiom"],
    ),
    ("git", &["git", "commit", "branch", "diff", "merge", "push", "pull", "repo", "stash"]),
    (
        "network",
        &[
            "rede", "network", "http", "api", "endpoint", "socket", "sock", "port", "servid", "server", "daemon",
            "host", "request", "client", "mcp", "bridge",
        ],
    ),
    (
        "data",
        &[
            "banco", "databas", "db", "sqlite", "sql", "tabel", "table", "schema", "json", "csv", "yaml", "toml",
            "markdown", "backup", "export", "import", "wal",
        ],
    ),
    (
        "agent",
        &[
            "agent",
            "subagent",
            "worker",
            "deleg",
            "background",
            "tool",
            "ferrament",
            "skill",
            "workflow",
            "prompt",
            "context",
        ],
    ),
    (
        "filesys",
        &["past", "folder", "dir", "caminh", "path", "zip", "tar", "zst", "espac", "disk", "disc", "tamanh", "size"],
    ),
    (
        "security",
        &["seguranc", "secur", "secret", "segred", "chav", "key", "privac", "privat", "permiss", "sandbox", "isolat"],
    ),
];
