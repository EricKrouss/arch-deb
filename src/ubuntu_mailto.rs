use std::collections::BTreeSet;

/// Validate the URI after `mailto:` without changing what the guest receives.
pub(crate) fn valid_mailto_target(remainder: &str) -> bool {
    let (recipients, query) = remainder
        .split_once('?')
        .map_or((remainder, None), |(recipients, query)| {
            (recipients, Some(query))
        });
    if !recipients.is_empty() && !recipients.split(',').all(valid_recipient) {
        return false;
    }

    let mut seen = BTreeSet::new();
    query.is_none_or(|query| {
        query.split('&').all(|field| {
            let Some((name, value)) = field.split_once('=') else {
                return false;
            };
            let Some(name) = decode_component(name).map(|name| name.to_ascii_lowercase()) else {
                return false;
            };
            let body = match name.as_str() {
                "body" => true,
                "to" | "cc" | "bcc" | "subject" | "keywords" => false,
                _ => return false,
            };
            seen.insert(name) && decode_component(value).is_some_and(|text| valid_text(&text, body))
        })
    })
}

fn valid_recipient(recipient: &str) -> bool {
    // Leave mailbox syntax and address resolution to the composing app.
    let Some((local, domain)) = recipient.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && decode_component(recipient).is_some_and(|text| valid_text(&text, false))
}

fn decode_component(component: &str) -> Option<String> {
    if component.chars().any(char::is_whitespace) {
        return None;
    }
    let mut bytes = component.bytes();
    let mut decoded = Vec::with_capacity(component.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)? as u8;
            let low = char::from(bytes.next()?).to_digit(16)? as u8;
            decoded.push((high << 4) | low);
        } else if byte.is_ascii_alphanumeric()
            || b"-._~!$'()*+,:@".contains(&byte)
            || !byte.is_ascii()
        {
            decoded.push(byte);
        } else {
            return None;
        }
    }
    String::from_utf8(decoded).ok()
}

fn valid_text(text: &str, body: bool) -> bool {
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        match character {
            '\r' if body && chars.next() == Some('\n') => (),
            '\n' if body => (),
            '\u{2028}' | '\u{2029}' if !body => return false,
            _ if character.is_control() => return false,
            _ => (),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::valid_mailto_target;

    #[test]
    fn accepts_bare_compose_recipients_and_standard_fields() {
        for target in [
            "",
            "one+qa@example.invalid,two@example.invalid",
            "user@example.invalid?subject=Draft%20only&body=First%0D%0ASecond%0AThird",
            "?to=user@example.invalid&CC=team@example.invalid&bcc=other@example.invalid",
            "?subject=&body=&keywords=one,two",
            "?%53ubject=caf%C3%A9&body=naïve%20%23%3F%26%3D%25%3B+",
            "%22not%40me%22@example.invalid",
            "δοκιμή@παράδειγμα.invalid",
        ] {
            assert!(valid_mailto_target(target), "rejected {target:?}");
        }
    }

    #[test]
    fn rejects_malformed_syntax_escapes_and_utf8() {
        for target in [
            "missing-at",
            "@example.invalid",
            "one@example.invalid,",
            "one@@example.invalid",
            "//example.invalid",
            "one@example.invalid?",
            "one@example.invalid#fragment",
            "?subject=draft#fragment",
            "?subject=raw space",
            "?subject=raw?separator",
            "?subject=raw=value",
            "?subject=raw;semicolon",
            "?subject=broken%",
            "?subject=broken%2",
            "?subject=broken%XZ",
            "?subject=%C3%28",
            "?subject=one&&body=draft",
            "?subject=one&body",
        ] {
            assert!(!valid_mailto_target(target), "accepted {target:?}");
        }
    }

    #[test]
    fn rejects_header_controls_duplicate_fields_and_extensions() {
        for target in [
            "one%0A@example.invalid",
            "?to=one%0D%0A@example.invalid",
            "?cc=one%0A@example.invalid",
            "?subject=a%0db",
            "?subject=a%0ab",
            "?subject=a%00b",
            "?subject=a%E2%80%A8b",
            "?body=a\nb",
            "?body=a%00b",
            "?body=a%09b",
            "?body=a%0Db",
            "?body=%C2%85",
            "?Subject=one&%73ubject=two",
            "?subject=one&attachment=draft.txt",
            "?%61ttach=draft.txt",
            "?from=someone@example.invalid",
            "?content-type=text%2Fplain",
            "?x-custom=one",
        ] {
            assert!(!valid_mailto_target(target), "accepted {target:?}");
        }
    }
}
