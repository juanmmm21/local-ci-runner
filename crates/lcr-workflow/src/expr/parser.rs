//! Lexer y parser de expresiones a un árbol sintáctico.
//!
//! Precedencia, de más a menos fuerte (documentación de Actions): `()` `[]` `.`, `!`,
//! `<` `<=` `>` `>=`, `==` `!=`, `&&`, `||`.

use super::ExprError;
use super::value::{ExprValue, parse_number_text};

/// Profundidad máxima de anidamiento: una expresión hostil con miles de paréntesis no debe
/// desbordar la pila del runner.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(ExprValue),
    /// Un contexto con nombre (`github`, `matrix`…), en minúsculas.
    Context(String),
    Property(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    /// `.*` o `[*]`: aplica lo que venga detrás a cada elemento.
    Wildcard(Box<Expr>),
    Not(Box<Expr>),
    Compare(CompareOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    /// Llamada a función, con el nombre en minúsculas.
    Call(String, Vec<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Expr {
    /// Si la expresión llama a alguna función de estado; si no, un `if:` lleva un `success() &&`
    /// implícito.
    pub fn uses_status_function(&self) -> bool {
        match self {
            Expr::Call(name, args) => {
                matches!(
                    name.as_str(),
                    "success" | "failure" | "always" | "cancelled"
                ) || args.iter().any(Expr::uses_status_function)
            }
            Expr::Literal(_) | Expr::Context(_) => false,
            Expr::Property(inner, _) | Expr::Wildcard(inner) | Expr::Not(inner) => {
                inner.uses_status_function()
            }
            Expr::Index(a, b) | Expr::Compare(_, a, b) | Expr::And(a, b) | Expr::Or(a, b) => {
                a.uses_status_function() || b.uses_status_function()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Literal(ExprValue),
    Ident(String),
    Dot,
    Star,
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Not,
    Op(CompareOp),
    And,
    Or,
}

struct Lexed {
    token: Token,
    column: usize,
}

fn tokenize(source: &str) -> Result<Vec<Lexed>, ExprError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let column = index + 1;
        if c.is_whitespace() {
            index += 1;
            continue;
        }
        let two: String = chars[index..chars.len().min(index + 2)].iter().collect();
        let (token, width) = match (c, two.as_str()) {
            (_, "==") => (Token::Op(CompareOp::Eq), 2),
            (_, "!=") => (Token::Op(CompareOp::Ne), 2),
            (_, "<=") => (Token::Op(CompareOp::Le), 2),
            (_, ">=") => (Token::Op(CompareOp::Ge), 2),
            (_, "&&") => (Token::And, 2),
            (_, "||") => (Token::Or, 2),
            ('<', _) => (Token::Op(CompareOp::Lt), 1),
            ('>', _) => (Token::Op(CompareOp::Gt), 1),
            ('!', _) => (Token::Not, 1),
            ('.', _) if !chars.get(index + 1).is_some_and(char::is_ascii_digit) => (Token::Dot, 1),
            ('*', _) => (Token::Star, 1),
            (',', _) => (Token::Comma, 1),
            ('(', _) => (Token::LParen, 1),
            (')', _) => (Token::RParen, 1),
            ('[', _) => (Token::LBracket, 1),
            (']', _) => (Token::RBracket, 1),
            ('\'', _) => {
                let (text, width) = lex_string(&chars[index..], column)?;
                (Token::Literal(ExprValue::String(text)), width)
            }
            _ if c.is_ascii_digit() || c == '-' || c == '+' || c == '.' => {
                let width = number_width(&chars[index..]);
                let text: String = chars[index..index + width].iter().collect();
                let number = parse_number_text(&text);
                if number.is_nan() {
                    return Err(ExprError::Syntax {
                        column,
                        message: format!("invalid number `{text}`"),
                    });
                }
                (Token::Literal(ExprValue::Number(number)), width)
            }
            _ if c.is_ascii_alphabetic() || c == '_' => {
                let width = chars[index..]
                    .iter()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                    .count();
                let word: String = chars[index..index + width].iter().collect();
                let token = match word.as_str() {
                    "true" => Token::Literal(ExprValue::Bool(true)),
                    "false" => Token::Literal(ExprValue::Bool(false)),
                    "null" => Token::Literal(ExprValue::Null),
                    "NaN" => Token::Literal(ExprValue::Number(f64::NAN)),
                    "Infinity" => Token::Literal(ExprValue::Number(f64::INFINITY)),
                    _ => Token::Ident(word),
                };
                (token, width)
            }
            _ => {
                return Err(ExprError::Syntax {
                    column,
                    message: format!("unexpected character `{c}`"),
                });
            }
        };
        tokens.push(Lexed { token, column });
        index += width;
    }
    Ok(tokens)
}

/// Largo de un número: signo opcional, dígitos, letras (hexadecimal, exponente), puntos y el
/// signo de un exponente decimal. Lo que no sea un número válido lo rechaza después la conversión.
fn number_width(chars: &[char]) -> usize {
    let is_hex = chars.iter().take(3).any(|c| matches!(c, 'x' | 'X'));
    let mut width = usize::from(matches!(chars.first(), Some('-' | '+')));
    while let Some(&c) = chars.get(width) {
        let exponent_sign =
            matches!(c, '-' | '+') && !is_hex && width > 0 && matches!(chars[width - 1], 'e' | 'E');
        if c.is_ascii_alphanumeric() || c == '.' || exponent_sign {
            width += 1;
        } else {
            break;
        }
    }
    width
}

/// Cadena entre comillas simples; `''` dentro es una comilla.
fn lex_string(chars: &[char], column: usize) -> Result<(String, usize), ExprError> {
    let mut text = String::new();
    let mut index = 1;
    while index < chars.len() {
        if chars[index] == '\'' {
            if chars.get(index + 1) == Some(&'\'') {
                text.push('\'');
                index += 2;
                continue;
            }
            return Ok((text, index + 1));
        }
        text.push(chars[index]);
        index += 1;
    }
    Err(ExprError::Syntax {
        column,
        message: "unterminated string".to_owned(),
    })
}

/// Convierte el texto de una expresión (sin `${{ }}`) en su árbol.
pub fn parse_expression(source: &str) -> Result<Expr, ExprError> {
    let tokens = tokenize(source)?;
    if tokens.is_empty() {
        return Err(ExprError::Syntax {
            column: 1,
            message: "empty expression".to_owned(),
        });
    }
    let mut parser = Parser {
        tokens,
        position: 0,
        depth: 0,
        end_column: source.chars().count() + 1,
    };
    let expr = parser.or()?;
    if let Some(extra) = parser.tokens.get(parser.position) {
        return Err(ExprError::Syntax {
            column: extra.column,
            message: "unexpected token after the end of the expression".to_owned(),
        });
    }
    Ok(expr)
}

struct Parser {
    tokens: Vec<Lexed>,
    position: usize,
    depth: usize,
    end_column: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position).map(|lexed| &lexed.token)
    }

    fn column(&self) -> usize {
        self.tokens
            .get(self.position)
            .map_or(self.end_column, |lexed| lexed.column)
    }

    fn advance(&mut self) -> Option<Token> {
        let token = self
            .tokens
            .get(self.position)
            .map(|lexed| lexed.token.clone());
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    fn expect(&mut self, expected: &Token, what: &str) -> Result<(), ExprError> {
        if self.peek() == Some(expected) {
            self.position += 1;
            Ok(())
        } else {
            Err(self.error(&format!("expected {what}")))
        }
    }

    fn error(&self, message: &str) -> ExprError {
        ExprError::Syntax {
            column: self.column(),
            message: message.to_owned(),
        }
    }

    fn enter(&mut self) -> Result<(), ExprError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("expression nested too deeply"));
        }
        Ok(())
    }

    fn or(&mut self) -> Result<Expr, ExprError> {
        self.enter()?;
        let mut left = self.and()?;
        while self.peek() == Some(&Token::Or) {
            self.position += 1;
            let right = self.and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        self.depth -= 1;
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.equality()?;
        while self.peek() == Some(&Token::And) {
            self.position += 1;
            let right = self.equality()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.comparison()?;
        while let Some(Token::Op(op @ (CompareOp::Eq | CompareOp::Ne))) = self.peek().cloned() {
            self.position += 1;
            let right = self.comparison()?;
            left = Expr::Compare(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.unary()?;
        while let Some(Token::Op(
            op @ (CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge),
        )) = self.peek().cloned()
        {
            self.position += 1;
            let right = self.unary()?;
            left = Expr::Compare(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, ExprError> {
        if self.peek() == Some(&Token::Not) {
            self.position += 1;
            self.enter()?;
            let inner = self.unary()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, ExprError> {
        let mut expr = self.primary()?;
        loop {
            match self.peek() {
                Some(Token::Dot) => {
                    self.position += 1;
                    let column = self.column();
                    match self.advance() {
                        Some(Token::Star) => expr = Expr::Wildcard(Box::new(expr)),
                        Some(Token::Ident(name)) => expr = Expr::Property(Box::new(expr), name),
                        // `x.true` o `x.null` son nombres de propiedad válidos.
                        Some(Token::Literal(ExprValue::Bool(flag))) => {
                            expr = Expr::Property(Box::new(expr), flag.to_string());
                        }
                        Some(Token::Literal(ExprValue::Null)) => {
                            expr = Expr::Property(Box::new(expr), "null".to_owned());
                        }
                        _ => {
                            return Err(ExprError::Syntax {
                                column,
                                message: "expected a property name or `*` after `.`".to_owned(),
                            });
                        }
                    }
                }
                Some(Token::LBracket) => {
                    self.position += 1;
                    if self.peek() == Some(&Token::Star) {
                        self.position += 1;
                        self.expect(&Token::RBracket, "`]`")?;
                        expr = Expr::Wildcard(Box::new(expr));
                    } else {
                        let index = self.or()?;
                        self.expect(&Token::RBracket, "`]`")?;
                        expr = Expr::Index(Box::new(expr), Box::new(index));
                    }
                }
                _ => return Ok(expr),
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, ExprError> {
        let column = self.column();
        match self.advance() {
            Some(Token::Literal(value)) => Ok(Expr::Literal(value)),
            Some(Token::LParen) => {
                let inner = self.or()?;
                self.expect(&Token::RParen, "`)`")?;
                Ok(inner)
            }
            Some(Token::Ident(name)) => {
                if self.peek() == Some(&Token::LParen) {
                    self.position += 1;
                    let mut args = Vec::new();
                    if self.peek() != Some(&Token::RParen) {
                        loop {
                            args.push(self.or()?);
                            if self.peek() == Some(&Token::Comma) {
                                self.position += 1;
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect(&Token::RParen, "`)` closing the function call")?;
                    Ok(Expr::Call(name.to_lowercase(), args))
                } else {
                    Ok(Expr::Context(name.to_lowercase()))
                }
            }
            Some(_) => Err(ExprError::Syntax {
                column,
                message: "expected a value, a context or a function call".to_owned(),
            }),
            None => Err(ExprError::Syntax {
                column,
                message: "unexpected end of expression".to_owned(),
            }),
        }
    }
}
