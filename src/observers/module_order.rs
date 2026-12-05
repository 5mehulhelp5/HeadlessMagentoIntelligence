use std::collections::BTreeSet;

use crate::php::{Lexer, Token, unquote};

pub(super) fn parse(text: &str) -> Option<Vec<(String, bool)>> {
    let mut input = Lexer::open(text)?;
    input.expect(Token::Word("return"))?;
    let first = input.next()?;
    let end = input.array_end(first)?;
    let mut order = None;
    input.entries(end, |input, key, value| {
        let Token::Quoted(key) = key else { return None };
        // An escaped double-quoted key can decode to a different PHP array key.
        if key.starts_with('"') && key.contains('\\') {
            return None;
        }
        if unquote(key) != "modules" {
            return input.literal(value, 0);
        }
        if order.is_some() {
            return None;
        }
        let end = input.array_end(value)?;
        let mut modules = Vec::new();
        let mut seen = BTreeSet::new();
        input.entries(end, |_, key, value| {
            let Token::Quoted(key) = key else { return None };
            let name = unquote(key);
            let (vendor, module) = name.split_once('_')?;
            if vendor.is_empty()
                || module.is_empty()
                || !vendor.bytes().all(|b| b.is_ascii_alphanumeric())
                || !module
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !seen.insert(name)
            {
                return None;
            }
            let enabled = match value {
                Token::Word("1" | "true") => true,
                Token::Word("0" | "false") => false,
                _ => return None,
            };
            modules.push((name.to_owned(), enabled));
            Some(())
        })?;
        order = Some(modules);
        Some(())
    })?;
    input.expect(Token::Punct(';'))?;
    input.finish()?;
    order
}

impl<'a> Lexer<'a> {
    fn array_end(&mut self, open: Token<'a>) -> Option<Token<'a>> {
        match open {
            Token::Punct('[') => Some(Token::Punct(']')),
            Token::Word("array") => {
                self.expect(Token::Punct('('))?;
                Some(Token::Punct(')'))
            }
            _ => None,
        }
    }

    fn entries(
        &mut self,
        end: Token<'a>,
        mut entry: impl FnMut(&mut Self, Token<'a>, Token<'a>) -> Option<()>,
    ) -> Option<()> {
        let mut key = self.next()?;
        while key != end {
            self.expect(Token::Arrow)?;
            let value = self.next()?;
            entry(self, key, value)?;
            let delimiter = self.next()?;
            if delimiter == end {
                return Some(());
            }
            if delimiter != Token::Punct(',') {
                return None;
            }
            key = self.next()?;
        }
        Some(())
    }

    // Only literal arrays, scalars and keys are needed for generated configuration.
    fn literal(&mut self, value: Token<'a>, depth: usize) -> Option<()> {
        if depth >= 64 {
            return None;
        }
        if let Some(end) = self.array_end(value) {
            let mut item = self.next()?;
            while item != end {
                self.literal(item, depth + 1)?;
                let mut delimiter = self.next()?;
                if delimiter == Token::Arrow {
                    if !matches!(item, Token::Quoted(_) | Token::Word(_)) {
                        return None;
                    }
                    let value = self.next()?;
                    self.literal(value, depth + 1)?;
                    delimiter = self.next()?;
                }
                if delimiter == end {
                    return Some(());
                }
                if delimiter != Token::Punct(',') {
                    return None;
                }
                item = self.next()?;
            }
            return Some(());
        }
        match value {
            Token::Quoted(_) | Token::Word("true" | "false" | "null") => Some(()),
            Token::Word(number)
                if number.bytes().any(|b| b.is_ascii_digit()) && number.parse::<f64>().is_ok() =>
            {
                Some(())
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn keeps_literal_order_and_skips_unrelated_php_strings_and_comments() {
        let contents = r#"<?php
            // return ['modules' => []];
            # Other deployment settings
            return [
                'system' => array('greeting' => 'It\'s literal', "price" => "\$name", -1.5e+2),
                'modules' => ['Test_Zeta' => 0, 'Test_Alpha' => true],
            ]; // Close the config ?> "#;
        assert_eq!(
            parse(contents).unwrap(),
            [("Test_Zeta".into(), false), ("Test_Alpha".into(), true)]
        );
    }

    #[test]
    fn refuses_unsupported_or_malformed_php_without_guessing_order() {
        for contents in [
            "return ['modules' => []];",
            "<?phpreturn ['modules' => []];",
            "<?php /* unterminated",
            "<?php return array['modules' => []];",
            "<?php return ['modules' => [] 'backend' => []];",
            "<?php return ['backend' => [], 'modules' => [], 'modules' => []];",
            "<?php return ['modules' => [1 => 1]];",
            "<?php return ['modules' => ['Test_Name'=>1,'Test_Name'=>0]];",
            "<?php return ['modules' => ['_Invalid'=>true]];",
            "<?php return ['modules' => ['Test_Invalid-Name'=>1]];",
            "<?php return ['modules' => ['Test_Name'=>2]];",
            "<?php return ['modules' => [], 'unclosed' => 'value];",
            "<?php return ['modules' => [], 'backend' => array('bad' => true]];",
            "<?php return ['modules' => [], 'backend' => [[1] => 1]];",
            "<?php return ['modules' => [], 'backend' => [1 2]];",
            "<?php return ['modules' => []]; ?> additional output",
            "<?php return ['modules' => []]; print('x');",
            "<?php return ['modules' => ['Test_Name'=>getenv('TEST')]];",
            r#"<?php return ['modules' => [], "modul\x65s" => []];"#,
            r#"<?php return ['modules' => [], 'backend' => "value $dynamic"];"#,
            "<?php return ['backend' => []];",
        ] {
            assert_eq!(parse(contents), None, "{contents}");
        }
        let nested = format!(
            "<?php return ['modules'=>[], 'deep'=>{}0{}];",
            "[".repeat(65),
            "]".repeat(65)
        );
        assert_eq!(parse(&nested), None);
    }
}
