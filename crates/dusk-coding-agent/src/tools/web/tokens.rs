//! Lexical normalization helpers: stemming, stopwords, and generic/filler filters for web ranking.

pub(super) fn stem_token(word: &str) -> &str {
    let stripped = word
        .strip_suffix("coes")
        .or_else(|| word.strip_suffix("cao"))
        .or_else(|| word.strip_suffix("mentos"))
        .or_else(|| word.strip_suffix("mento"))
        .or_else(|| word.strip_suffix("acao"))
        .or_else(|| word.strip_suffix("icos"))
        .or_else(|| word.strip_suffix("icas"))
        .or_else(|| word.strip_suffix("ico"))
        .or_else(|| word.strip_suffix("ica"))
        .or_else(|| word.strip_suffix("ando"))
        .or_else(|| word.strip_suffix("endo"))
        .or_else(|| word.strip_suffix("indo"))
        .or_else(|| word.strip_suffix("tion"))
        .or_else(|| word.strip_suffix("sion"))
        .or_else(|| word.strip_suffix("ing"))
        .or_else(|| word.strip_suffix("ed"))
        .or_else(|| word.strip_suffix("es"))
        .or_else(|| word.strip_suffix("ar"))
        .or_else(|| word.strip_suffix("er"))
        .or_else(|| word.strip_suffix("ir"))
        .or_else(|| word.strip_suffix('s'))
        .unwrap_or(word);
    if stripped.chars().count() >= 5 { stripped } else { word }
}

pub(super) fn is_important_short_token(word: &str) -> bool {
    matches!(
        word,
        "ai" | "ml"
            | "dl"
            | "nn"
            | "rl"
            | "go"
            | "js"
            | "ts"
            | "py"
            | "rs"
            | "db"
            | "os"
            | "ui"
            | "ux"
            | "io"
            | "ip"
            | "ci"
            | "cd"
            | "pr"
            | "mr"
            | "qa"
            | "vr"
            | "ar"
            | "xr"
            | "3d"
            | "4k"
            | "5g"
            | "c"
            | "r"
            | "dna"
            | "rna"
            | "api"
            | "sdk"
            | "cli"
            | "sql"
            | "llm"
            | "mcp"
            | "gpu"
            | "cpu"
            | "ssd"
            | "ram"
            | "jwt"
            | "tls"
            | "ssl"
            | "ssh"
            | "dns"
            | "tcp"
            | "udp"
            | "cdp"
            | "k8s"
            | "doi"
            | "hiv"
            | "mri"
            | "pcr"
    )
}

pub(super) fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        // English
        "a" | "an" | "and" | "the" | "for" | "how" | "from" | "with" | "what" | "when" | "that" | "this"
            | "are" | "was" | "were" | "have" | "has" | "had" | "can" | "will" | "about" | "into" | "your"
            | "their" | "does" | "why" | "where" | "which" | "who" | "whom" | "whose" | "its" | "our"
            | "out" | "off" | "over" | "under" | "between" | "through" | "during" | "before" | "after"
            | "above" | "below" | "each" | "few" | "more" | "most" | "other" | "some" | "such" | "only"
            | "own" | "same" | "than" | "too" | "very" | "just" | "should" | "could" | "would" | "there"
            | "here" | "then" | "now" | "also" | "not" | "but" | "all" | "any" | "both" | "been" | "being"
            | "in" | "on" | "at" | "to" | "of" | "by" | "as" | "is" | "be" | "it" | "or" | "if" | "do"
            // Portuguese (accent-folded; omits words already listed above such as "as", "do", "esta")
            | "o" | "os" | "um" | "uma" | "uns" | "umas" | "de" | "da" | "dos" | "das"
            | "em" | "no" | "na" | "nos" | "nas" | "por" | "pelo" | "pela" | "pelos" | "pelas" | "para"
            | "pra" | "com" | "sem" | "sob" | "sobre" | "entre" | "ate" | "apos" | "desde" | "contra"
            | "como" | "que" | "qual" | "quais" | "quem" | "onde" | "quando" | "porque" | "pois" | "mas"
            | "porem" | "contudo" | "entao" | "assim" | "tambem" | "ainda" | "muito" | "muita" | "muitos"
            | "muitas" | "mais" | "menos" | "pouco" | "todo" | "toda" | "todos" | "todas" | "cada"
            | "outro" | "outra" | "outros" | "outras" | "mesmo" | "mesma" | "isso" | "isto" | "aquilo"
            | "este" | "esta" | "estes" | "estas" | "esse" | "essa" | "esses" | "essas" | "aquele"
            | "aquela" | "aqui" | "ali" | "la" | "ser" | "ter" | "estar" | "fazer" | "usar" | "pode"
            | "podem" | "foi" | "foram" | "era" | "sao" | "estao" | "tem" | "nao" | "sim"
            | "voce" | "voces" | "ele" | "ela" | "eles" | "elas" | "meu" | "minha" | "seu" | "sua"
            | "nosso" | "nossa" | "se" | "ao" | "aos" | "ou" | "e" | "ja" | "so"
    )
}

pub(super) fn is_generic_query_word(word: &str) -> bool {
    matches!(
        word,
        "estudo"
            | "estudos"
            | "pesquisa"
            | "pesquisas"
            | "artigo"
            | "artigos"
            | "guia"
            | "resumo"
            | "detalhes"
            | "informacoes"
            | "informacao"
            | "explicacao"
            | "analise"
            | "comparativo"
            | "comparacao"
            | "melhor"
            | "melhores"
            | "completo"
            | "basico"
            | "introducao"
            | "lista"
            | "dicas"
            | "exemplos"
            | "exemplo"
            | "tudo"
            | "site"
            | "online"
            | "gratis"
            | "gratuito"
            | "atualizado"
            | "study"
            | "studies"
            | "research"
            | "article"
            | "articles"
            | "guide"
            | "overview"
            | "summary"
            | "details"
            | "analysis"
            | "review"
            | "reviews"
            | "best"
            | "top"
            | "complete"
            | "introduction"
            | "examples"
            | "example"
            | "documentation"
            | "docs"
            | "reference"
            | "tutorial"
            | "free"
            | "latest"
            | "new"
            | "info"
            | "information"
    )
}

pub(super) fn is_conversational_filler(word: &str) -> bool {
    matches!(
        word,
        "quais"
            | "qual"
            | "quero"
            | "preciso"
            | "saber"
            | "encontrar"
            | "buscar"
            | "mostrar"
            | "explique"
            | "explica"
            | "funciona"
            | "funcionam"
            | "significa"
            | "existe"
            | "existem"
            | "principal"
            | "principais"
            | "forma"
            | "jeito"
            | "maneira"
            | "coisas"
            | "want"
            | "need"
            | "know"
            | "find"
            | "show"
            | "explain"
            | "tell"
            | "please"
            | "help"
            | "good"
            | "way"
            | "ways"
            | "things"
            | "work"
            | "works"
            | "working"
            | "using"
    )
}
