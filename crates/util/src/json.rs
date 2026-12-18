use serde_json::value::RawValue;

#[derive(Clone, Copy)]
pub enum JsonFormat<'a> {
    Compact,
    Pretty { indent: &'a str, prefix: &'a str },
}

// Serializing a parsed value can round numbers, rewrite escapes, and discard duplicate keys.
pub fn format_json(value: &RawValue, format: JsonFormat<'_>) -> String {
    let mut output = String::with_capacity(value.get().len());
    let mut in_string = false;
    let mut escaped = false;
    let mut previous = None;
    let mut depth = 0;

    for character in value.get().chars() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if matches!(character, ' ' | '\t' | '\r' | '\n') {
            continue;
        }

        if let JsonFormat::Pretty { indent, prefix } = format {
            let closing = matches!(character, '}' | ']');
            let after_opening = matches!(previous, Some('{' | '['));
            if closing {
                depth -= 1;
            }
            if closing != after_opening || previous == Some(',') {
                output.push('\n');
                output.push_str(prefix);
                for _ in 0..depth {
                    output.push_str(indent);
                }
            } else if previous == Some(':') {
                output.push(' ');
            }
            if matches!(character, '{' | '[') {
                depth += 1;
            }
        }
        in_string = character == '"';
        output.push(character);
        previous = Some(character);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_formats_preserve_source_tokens() -> serde_json::Result<()> {
        let input = r#"  { "id": 1.2300, "id": -0, "a": [ 1e999, 123456789012345678901234567890 ],
            "str": "a  b\t\"{,:[]}\\\u4e2d\/中文\\" } "#;
        let compact = r#"{"id":1.2300,"id":-0,"a":[1e999,123456789012345678901234567890],"str":"a  b\t\"{,:[]}\\\u4e2d\/中文\\"}"#;
        let pretty = r#"{
  "id": 1.2300,
  "id": -0,
  "a": [
    1e999,
    123456789012345678901234567890
  ],
  "str": "a  b\t\"{,:[]}\\\u4e2d\/中文\\"
}"#;
        for source in [input, compact, pretty] {
            let value = serde_json::from_str(source)?;
            assert_eq!(format_json(value, JsonFormat::Compact), compact);
            assert_eq!(
                format_json(
                    value,
                    JsonFormat::Pretty {
                        indent: "  ",
                        prefix: ""
                    }
                ),
                pretty
            );
        }
        Ok(())
    }

    #[test]
    fn json_format_handles_empty_containers_and_scalars() -> serde_json::Result<()> {
        let format = JsonFormat::Pretty {
            indent: "\t",
            prefix: "  ",
        };
        let value = serde_json::from_str("[ { }, [ ], true, false, null ]")?;
        assert_eq!(
            format_json(value, format),
            "[\n  \t{},\n  \t[],\n  \ttrue,\n  \tfalse,\n  \tnull\n  ]"
        );
        for source in ["true", "null", "1E+03", r#""  []  ""#, "[]", "{}"] {
            let value = serde_json::from_str(source)?;
            assert_eq!(format_json(value, format), source);
            assert_eq!(format_json(value, JsonFormat::Compact), source);
        }
        Ok(())
    }
}
