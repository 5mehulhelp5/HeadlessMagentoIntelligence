use crate::php::{Lexer, Token, unquote};

const REGISTRAR: [&str; 4] = ["Magento", "Framework", "Component", "ComponentRegistrar"];

pub(super) fn area(bytes: &[u8]) -> Option<&'static str> {
    let mut input = Lexer::open(std::str::from_utf8(bytes).ok()?)?;

    if input.peek()? == Token::Word("declare") {
        input.expect(Token::Word("declare"))?;
        input.expect(Token::Punct('('))?;
        input.expect(Token::Word("strict_types"))?;
        input.expect(Token::Punct('='))?;
        if !matches!(input.next()?, Token::Word("0" | "1")) {
            return None;
        }
        input.expect(Token::Punct(')'))?;
        input.expect(Token::Punct(';'))?;
    }

    let alias = if input.peek()? == Token::Word("use") {
        input.expect(Token::Word("use"))?;
        let (_, imported) = qualified_name(&mut input)?;
        if !is_magento_registrar(&imported) {
            return None;
        }
        let alias = if input.peek()? == Token::Word("as") {
            input.expect(Token::Word("as"))?;
            identifier(input.next()?)?
        } else {
            imported[3]
        };
        input.expect(Token::Punct(';'))?;
        Some(alias)
    } else {
        None
    };

    // Identify the Magento class and a literal registration of this directory.
    // Expressions or additional executable statements are outside this subset.
    if !registrar_member(&mut input, alias)?.eq_ignore_ascii_case("register") {
        return None;
    }
    input.expect(Token::Punct('('))?;
    if registrar_member(&mut input, alias)? != "THEME" {
        return None;
    }
    input.expect(Token::Punct(','))?;
    let Token::Quoted(path) = input.next()? else {
        return None;
    };
    input.expect(Token::Punct(','))?;
    input.expect(Token::Word("__DIR__"))?;
    if input.peek()? == Token::Punct(',') {
        input.next()?;
    }
    input.expect(Token::Punct(')'))?;
    input.expect(Token::Punct(';'))?;
    input.finish()?;

    let mut path = unquote(path).split('/');
    let area = path.next()?;
    if !valid_part(path.next()?) || !valid_part(path.next()?) || path.next().is_some() {
        return None;
    }
    match area {
        "frontend" => Some("frontend"),
        "adminhtml" => Some("adminhtml"),
        "base" => Some("base"),
        _ => None,
    }
}

fn valid_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && !part.contains(['\\', '\'', '"'])
        && !part.chars().any(|ch| ch.is_control())
}

fn identifier(token: Token<'_>) -> Option<&str> {
    let Token::Word(name) = token else {
        return None;
    };
    let mut bytes = name.bytes();
    let first = bytes.next()?;
    ((first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(name)
}

fn qualified_name<'a>(input: &mut Lexer<'a>) -> Option<(bool, Vec<&'a str>)> {
    let absolute = input.peek()? == Token::Punct('\\');
    if absolute {
        input.next()?;
    }
    let mut parts = vec![identifier(input.next()?)?];
    while input.peek()? == Token::Punct('\\') {
        input.next()?;
        parts.push(identifier(input.next()?)?);
    }
    Some((absolute, parts))
}

fn is_magento_registrar(parts: &[&str]) -> bool {
    parts.len() == REGISTRAR.len()
        && parts
            .iter()
            .zip(REGISTRAR)
            .all(|(found, expected)| found.eq_ignore_ascii_case(expected))
}

fn registrar_member<'a>(input: &mut Lexer<'a>, alias: Option<&str>) -> Option<&'a str> {
    let (absolute, parts) = qualified_name(input)?;
    let matches_alias = !absolute
        && matches!(parts.as_slice(), [name] if alias.is_some_and(|alias| name.eq_ignore_ascii_case(alias)));
    let matches_full_name = is_magento_registrar(&parts)
        && (absolute || alias.is_none_or(|alias| !alias.eq_ignore_ascii_case("Magento")));
    if !matches_alias && !matches_full_name {
        return None;
    }
    input.expect(Token::Punct(':'))?;
    input.expect(Token::Punct(':'))?;
    identifier(input.next()?)
}

#[cfg(test)]
mod tests {
    use super::area;

    #[test]
    fn reads_aliased_registration_with_php_trivia() {
        let text = br#"<?php
            declare(strict_types = 1);
            # Registration for the package root
            use \Magento\Framework\Component\ComponentRegistrar as Registrar;
            Registrar /* core class */ ::register(Registrar::THEME, "frontend/Acme/shop-v2", __DIR__);
            // End ?> "#;
        assert_eq!(area(text), Some("frontend"));
    }

    #[test]
    fn rejects_nonliteral_names_and_unrelated_registrars() {
        let prefix = "use Magento\\Framework\\Component\\ComponentRegistrar;";
        for body in [
            "ComponentRegistrar::register(ComponentRegistrar::THEME, $name, __DIR__);",
            r#"ComponentRegistrar::register(ComponentRegistrar::THEME, "frontend/$vendor/shop", __DIR__);"#,
            "ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/' . 'shop', __DIR__);",
            "ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/shop', __DIR__ . '/other');",
            "ComponentRegistrar::register(ComponentRegistrar::MODULE, 'frontend/Acme/shop', __DIR__);",
            "// ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/shop', __DIR__);",
            "ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/../shop', __DIR__);",
            "ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/shop/extra', __DIR__);",
            "ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/shop', __DIR__); echo 'other code';",
            "Fake::register(ComponentRegistrar::THEME, 'frontend/Acme/shop', __DIR__);",
        ] {
            let code = format!("<?php\n{prefix}\n{body}");
            assert_eq!(area(code.as_bytes()), None, "{body}");
        }
        assert_eq!(
            area(
                br#"<?php
            use Acme\ComponentRegistrar;
            ComponentRegistrar::register(ComponentRegistrar::THEME, 'frontend/Acme/shop', __DIR__);
        "#
            ),
            None
        );
    }
}
