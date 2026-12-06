pub(crate) mod symbols;

// Tokenizes the literal PHP forms used by Magento deployment metadata.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    ClosePhp,
    Arrow,
    Quoted(&'a str),
    Word(&'a str),
    Punct(char),
    End,
}

#[derive(Clone, Copy)]
pub(crate) struct Lexer<'a>(&'a str);

impl<'a> Lexer<'a> {
    pub(crate) fn open(text: &'a str) -> Option<Self> {
        let body = text.trim_start().strip_prefix("<?php")?;
        body.starts_with(|c: char| c.is_ascii_whitespace())
            .then_some(Self(body))
    }

    pub(crate) fn peek(&self) -> Option<Token<'a>> {
        let mut lookahead = *self;
        lookahead.next()
    }

    pub(crate) fn finish(mut self) -> Option<()> {
        match self.next()? {
            Token::End => Some(()),
            Token::ClosePhp if self.0.trim().is_empty() => Some(()),
            _ => None,
        }
    }

    pub(crate) fn next(&mut self) -> Option<Token<'a>> {
        loop {
            self.0 = self.0.trim_start();
            if let Some(comment) = self.0.strip_prefix("/*") {
                self.0 = comment.split_once("*/")?.1;
            } else if self.0.starts_with("//")
                || (self.0.starts_with('#') && !self.0.starts_with("#["))
            {
                // A close tag ends PHP even inside a line comment.
                let end = self.0.find(['\n', '\r']).unwrap_or(self.0.len());
                let end = self.0[..end].find("?>").unwrap_or(end);
                self.0 = &self.0[end..];
            } else {
                break;
            }
        }
        let source = self.0;
        if let Some(rest) = source.strip_prefix("?>") {
            self.0 = rest;
            return Some(Token::ClosePhp);
        }
        if let Some(rest) = source.strip_prefix("=>") {
            self.0 = rest;
            return Some(Token::Arrow);
        }
        let Some(first) = source.chars().next() else {
            return Some(Token::End);
        };
        if matches!(first, '\'' | '"') {
            let mut chars = source.char_indices().skip(1).peekable();
            while let Some((index, ch)) = chars.next() {
                if ch == first {
                    let end = index + 1;
                    self.0 = &source[end..];
                    return Some(Token::Quoted(&source[..end]));
                }
                if ch == '\\' {
                    chars.next()?;
                } else if ch == '$'
                    && first == '"'
                    && chars.peek().is_some_and(|(_, next)| {
                        *next == '{' || *next == '_' || next.is_alphabetic() || !next.is_ascii()
                    })
                {
                    return None;
                }
            }
            return None;
        }
        let end = source
            .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '+' | '-'))
            .unwrap_or(source.len());
        if end > 0 {
            self.0 = &source[end..];
            return Some(Token::Word(&source[..end]));
        }
        self.0 = &source[first.len_utf8()..];
        Some(Token::Punct(first))
    }

    pub(crate) fn expect(&mut self, token: Token<'a>) -> Option<()> {
        (self.next()? == token).then_some(())
    }
}

pub(crate) fn unquote(token: &str) -> &str {
    &token[1..token.len() - 1]
}
