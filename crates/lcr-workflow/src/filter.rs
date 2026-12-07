//! Patrones de los filtros de `on:` (`branches`, `tags`, `paths` y sus `-ignore`), con las reglas
//! de la «filter pattern cheat sheet» de GitHub:
//!
//! - `*` cualquier cosa salvo `/`; `**` cualquier cosa; `**/` cero o más carpetas.
//! - `?` y `+` repiten el carácter (o la clase) anterior: cero o una vez, una o más.
//! - `[a-z0-9]` un carácter de la clase; `\` escapa el siguiente.
//! - `!` al principio niega: en una lista manda el último patrón que coincide.

use std::fmt;

/// Por qué un patrón no se puede usar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError {
    pub pattern: String,
    pub reason: &'static str,
}

impl fmt::Display for PatternError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid pattern `{}`: {}",
            self.pattern, self.reason
        )
    }
}

impl std::error::Error for PatternError {}

/// Rangos inclusivos de una clase `[...]`.
type CharRanges = Vec<(char, char)>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Char(char),
    Class(CharRanges),
    /// `*`
    AnyInSegment,
    /// `**`
    AnyAll,
    /// `**/`
    AnyDirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Once,
    Optional,
    OneOrMore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    atom: Atom,
    repeat: Repeat,
}

/// Un patrón ya analizado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterPattern {
    negated: bool,
    tokens: Vec<Token>,
}

impl FilterPattern {
    pub fn parse(pattern: &str) -> Result<Self, PatternError> {
        let error = |reason| PatternError {
            pattern: pattern.to_owned(),
            reason,
        };
        let (negated, body) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern),
        };
        if body.is_empty() {
            return Err(error("the pattern is empty"));
        }
        let chars: Vec<char> = body.chars().collect();
        let mut tokens: Vec<Token> = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let current = chars[index];
            index += 1;
            let atom = match current {
                '*' if chars.get(index) == Some(&'*') => {
                    index += 1;
                    if chars.get(index) == Some(&'/') {
                        index += 1;
                        Atom::AnyDirs
                    } else {
                        Atom::AnyAll
                    }
                }
                '*' => Atom::AnyInSegment,
                '?' | '+' => {
                    let Some(previous) = tokens.last_mut() else {
                        return Err(error("`?` and `+` need a character before them"));
                    };
                    let repeatable = matches!(previous.atom, Atom::Char(_) | Atom::Class(_));
                    if !repeatable || previous.repeat != Repeat::Once {
                        return Err(error("`?` and `+` can only follow a character or a class"));
                    }
                    previous.repeat = if current == '?' {
                        Repeat::Optional
                    } else {
                        Repeat::OneOrMore
                    };
                    continue;
                }
                '\\' => {
                    let Some(escaped) = chars.get(index) else {
                        return Err(error("the pattern ends with a lone `\\`"));
                    };
                    index += 1;
                    Atom::Char(*escaped)
                }
                '[' => {
                    let (class, next) = parse_class(&chars, index).map_err(error)?;
                    index = next;
                    Atom::Class(class)
                }
                other => Atom::Char(other),
            };
            tokens.push(Token {
                atom,
                repeat: Repeat::Once,
            });
        }
        Ok(Self { negated, tokens })
    }

    pub fn is_negated(&self) -> bool {
        self.negated
    }

    /// Si el texto coincide con el patrón, sin tener en cuenta la negación.
    pub fn matches(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        let mut failed = vec![false; (self.tokens.len() + 1) * (text.len() + 1)];
        match_from(&self.tokens, 0, &text, 0, &mut failed)
    }
}

/// Lee una clase `[...]` desde justo después del `[`; devuelve los rangos y dónde sigue.
fn parse_class(chars: &[char], start: usize) -> Result<(CharRanges, usize), &'static str> {
    let mut ranges = Vec::new();
    let mut index = start;
    loop {
        let Some(&current) = chars.get(index) else {
            return Err("a `[` class is never closed");
        };
        index += 1;
        let low = match current {
            ']' if ranges.is_empty() => return Err("a `[]` class is empty"),
            ']' => return Ok((ranges, index)),
            '\\' => {
                let Some(&escaped) = chars.get(index) else {
                    return Err("a `[` class is never closed");
                };
                index += 1;
                escaped
            }
            other => other,
        };
        let is_range =
            chars.get(index) == Some(&'-') && chars.get(index + 1).is_some_and(|c| *c != ']');
        if is_range {
            let high = chars[index + 1];
            index += 2;
            if high < low {
                return Err("a class range goes backwards");
            }
            ranges.push((low, high));
        } else {
            ranges.push((low, low));
        }
    }
}

fn atom_accepts(atom: &Atom, character: char) -> bool {
    match atom {
        Atom::Char(expected) => *expected == character,
        Atom::Class(ranges) => ranges
            .iter()
            .any(|(low, high)| (*low..=*high).contains(&character)),
        Atom::AnyInSegment | Atom::AnyAll | Atom::AnyDirs => false,
    }
}

/// Búsqueda con vuelta atrás; `failed` recuerda los pares (token, posición) que ya fallaron, así
/// que un patrón con muchos `*` no se vuelve exponencial.
fn match_from(
    tokens: &[Token],
    token: usize,
    text: &[char],
    position: usize,
    failed: &mut [bool],
) -> bool {
    let key = token * (text.len() + 1) + position;
    if failed[key] {
        return false;
    }
    let matched = match tokens.get(token) {
        None => position == text.len(),
        Some(current) => match &current.atom {
            Atom::AnyInSegment => {
                let mut end = position;
                loop {
                    if match_from(tokens, token + 1, text, end, failed) {
                        break true;
                    }
                    if end == text.len() || text[end] == '/' {
                        break false;
                    }
                    end += 1;
                }
            }
            Atom::AnyAll => {
                (position..=text.len()).any(|end| match_from(tokens, token + 1, text, end, failed))
            }
            Atom::AnyDirs => {
                match_from(tokens, token + 1, text, position, failed)
                    || (position..text.len())
                        .filter(|end| text[*end] == '/')
                        .any(|end| match_from(tokens, token + 1, text, end + 1, failed))
            }
            atom => {
                let accepts = |at: usize| text.get(at).is_some_and(|c| atom_accepts(atom, *c));
                match current.repeat {
                    Repeat::Once => {
                        accepts(position)
                            && match_from(tokens, token + 1, text, position + 1, failed)
                    }
                    Repeat::Optional => {
                        (accepts(position)
                            && match_from(tokens, token + 1, text, position + 1, failed))
                            || match_from(tokens, token + 1, text, position, failed)
                    }
                    Repeat::OneOrMore => {
                        let mut end = position;
                        let mut found = false;
                        while accepts(end) {
                            end += 1;
                            if match_from(tokens, token + 1, text, end, failed) {
                                found = true;
                                break;
                            }
                        }
                        found
                    }
                }
            }
        },
    };
    if !matched {
        failed[key] = true;
    }
    matched
}

/// Una lista de patrones (`branches: [main, 'feat/**', '!feat/old']`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternList {
    patterns: Vec<FilterPattern>,
}

impl PatternList {
    /// Comprueba cada patrón y que haya al menos uno sin `!`: GitHub no admite una lista solo de
    /// negaciones (para eso está `-ignore`). Devuelve el índice del patrón que falla.
    pub fn parse(patterns: &[String]) -> Result<Self, (usize, PatternError)> {
        let parsed = patterns
            .iter()
            .enumerate()
            .map(|(index, pattern)| FilterPattern::parse(pattern).map_err(|error| (index, error)))
            .collect::<Result<Vec<_>, _>>()?;
        if !parsed.is_empty() && parsed.iter().all(FilterPattern::is_negated) {
            return Err((
                0,
                PatternError {
                    pattern: patterns.first().cloned().unwrap_or_default(),
                    reason: "a list with only `!` patterns matches nothing; use the `-ignore` filter instead",
                },
            ));
        }
        Ok(Self { patterns: parsed })
    }

    /// Manda el último patrón que coincide: positivo incluye, negado excluye.
    pub fn matches(&self, text: &str) -> bool {
        self.patterns
            .iter()
            .rev()
            .find(|pattern| pattern.matches(text))
            .is_some_and(|pattern| !pattern.is_negated())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        FilterPattern::parse(pattern).unwrap().matches(text)
    }

    fn list(patterns: &[&str]) -> PatternList {
        let owned: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
        PatternList::parse(&owned).unwrap()
    }

    // Ejemplos de la «filter pattern cheat sheet» de la documentación de GitHub.
    #[test]
    fn branch_and_tag_examples() {
        assert!(matches("feature/*", "feature/my-branch"));
        assert!(!matches("feature/*", "feature/beta-a/my-branch"));
        assert!(matches("feature/**", "feature/beta-a/my-branch"));
        assert!(matches("*", "main"));
        assert!(!matches("*", "releases/v1"));
        assert!(matches("**", "releases/10"));
        assert!(matches("v2*", "v2.0"));
        assert!(matches("v[12].[0-9]+.[0-9]+", "v1.10.1"));
        assert!(matches("v[12].[0-9]+.[0-9]+", "v2.0.0"));
        assert!(!matches("v[12].[0-9]+.[0-9]+", "v3.0.0"));
        assert!(!matches("v[12].[0-9]+.[0-9]+", "v1..0"));
    }

    #[test]
    fn path_examples() {
        assert!(matches("*", "README.md"));
        assert!(!matches("*", "docs/README.md"));
        assert!(matches("*.jsx?", "page.js"));
        assert!(matches("*.jsx?", "page.jsx"));
        assert!(matches("**", "all/the/files.md"));
        assert!(matches("*.js", "app.js"));
        assert!(!matches("*.js", "src/app.js"));
        assert!(matches("**.js", "index.js"));
        assert!(matches("**.js", "src/js/app.js"));
        assert!(matches("docs/*", "docs/README.md"));
        assert!(!matches("docs/*", "docs/mona/octocat.txt"));
        assert!(matches("docs/**", "docs/mona/octocat.txt"));
        assert!(matches("docs/**/*.md", "docs/README.md"));
        assert!(matches("docs/**/*.md", "docs/a/markdown/file.md"));
        assert!(matches("**/docs/**", "docs/hello.md"));
        assert!(matches("**/docs/**", "space/docs/plan/space.doc"));
        assert!(matches("**/README.md", "README.md"));
        assert!(matches("**/README.md", "js/README.md"));
        assert!(matches("**/*src/**", "a/src/app.js"));
        assert!(matches("**/*src/**", "my-src/code/js/app.js"));
        assert!(matches("**/*-post.md", "my-post.md"));
        assert!(matches("**/*-post.md", "path/their-post.md"));
        assert!(matches("**/migrate-*.sql", "database/migrate-v1.0.sql"));
        assert!(!matches("**/migrate-*.sql", "db/migrate-v1/up.sql"));
    }

    #[test]
    fn negations_follow_the_last_match() {
        let markdown = list(&["*.md", "!README.md"]);
        assert!(markdown.matches("hello.md"));
        assert!(!markdown.matches("README.md"));
        assert!(!markdown.matches("docs/hello.md"));

        let back_in = list(&["*.md", "!README.md", "README*"]);
        assert!(back_in.matches("README.md"));
        assert!(back_in.matches("README.doc"));
    }

    #[test]
    fn escapes_and_classes_are_literal() {
        assert!(matches(r"v\*", "v*"));
        assert!(!matches(r"v\*", "v1"));
        assert!(matches("[a-c]x", "bx"));
        assert!(!matches("[a-c]x", "dx"));
        assert!(matches("a+b", "aaab"));
        assert!(!matches("a+b", "b"));
        assert!(matches("ab?c", "ac"));
    }

    #[test]
    fn broken_patterns_are_errors() {
        assert!(FilterPattern::parse("").is_err());
        assert!(FilterPattern::parse("!").is_err());
        assert!(FilterPattern::parse("[ab").is_err());
        assert!(FilterPattern::parse("[]").is_err());
        assert!(FilterPattern::parse("[z-a]").is_err());
        assert!(FilterPattern::parse("+main").is_err());
        assert!(FilterPattern::parse("*?").is_err());
        assert!(FilterPattern::parse(r"main\").is_err());
        let only_negated = vec!["!main".to_owned()];
        assert!(PatternList::parse(&only_negated).is_err());
    }

    #[test]
    fn many_stars_stay_fast() {
        let pattern = "*a*a*a*a*a*a*a*a*a*a*b";
        let text = "a".repeat(200);
        assert!(!matches(pattern, &text));
    }
}
