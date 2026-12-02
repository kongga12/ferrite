//! JSONC(주석과 끝 쉼표를 허용하는 JSON): VS Code 확장의 language-configuration.json, deno.jsonc 등.

/// 주석(`//`, `/* */`)과 끝 쉼표를 빼 serde_json이 읽게 한다. 문자열 안은 그대로 둔다.
pub fn strip(text: &str) -> String {
    let mut code = String::with_capacity(text.len());
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            code.push(c);
            if c == '\\' {
                code.extend(chars.next());
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                code.push(c);
            }
            ('/', Some('/')) => while chars.next_if(|&n| n != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                code.push(' ');
            }
            _ => code.push(c),
        }
    }
    // 끝 쉼표: 공백 뒤에 `}`·`]`가 오는 쉼표(문자열 밖).
    let chars: Vec<char> = code.chars().collect();
    let mut out = String::with_capacity(code.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if c == '\\' {
                out.push(c);
                i += 1;
                if let Some(&n) = chars.get(i) {
                    out.push(n);
                }
            } else {
                in_string = c != '"';
                out.push(c);
            }
            i += 1;
            continue;
        }
        in_string = c == '"';
        let trailing = c == ','
            && chars[i + 1..]
                .iter()
                .find(|n| !n.is_whitespace())
                .is_some_and(|n| matches!(n, '}' | ']'));
        if !trailing {
            out.push(c);
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 주석과_끝_쉼표를_뺀다() {
        let text = "\u{feff}{\n // 주석\n \"a\": \"http://x/*y*/\", /* 블록 */\n \"b\": [1, 2,],\n \"c\": \"\\\"//\",\n}";
        let v: serde_json::Value = serde_json::from_str(&strip(text)).unwrap();
        assert_eq!(v["a"], "http://x/*y*/");
        assert_eq!(v["b"], serde_json::json!([1, 2]));
        assert_eq!(v["c"], "\"//");
    }
}
