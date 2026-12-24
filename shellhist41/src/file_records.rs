use crate::BashHistoryFormat;
use crate::bash;

pub(super) fn strip_line_ending(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n")
        .map_or(line, |line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn decode_zsh_metafied(raw: &[u8]) -> Vec<u8> {
    let mut raw = raw.iter().copied().peekable();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = raw.next() {
        let byte = if byte == 0x83 {
            // Zsh metafies NUL and non-ASCII bytes. In particular, a
            // damaged escape must not consume the physical line ending.
            raw.next_if(|&next| next == 0x20 || !next.is_ascii())
                .map_or(0, |next| next ^ 0x20)
        } else {
            byte
        };
        decoded.push(byte);
    }
    decoded
}

fn mark_invalid_history_bytes(raw: &[u8]) -> String {
    let mut text = String::with_capacity(raw.len());
    for chunk in raw.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            // Keep the record boundary so a bad line invalidates its whole
            // multiline command. A NUL cannot appear in executable shell text.
            text.push('\0');
        }
    }
    text
}

pub(super) fn visit_bash_history(
    raw: &[u8],
    marker: u8,
    format: BashHistoryFormat,
    mut emit: impl FnMut(&str),
) {
    let mut context = bash::LineContext::default();
    let mut push = |record: &[u8]| {
        if let Ok(command) = std::str::from_utf8(record) {
            emit_history_command(&mut emit, command);
        }
    };
    let mut record = Vec::new();
    let mut record_lines = 0;
    let mut complete_line = false;
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        let timestamp = context.timestamp(line, marker, format);
        complete_line = line.ends_with(b"\n");
        if timestamp {
            push(&record);
            record.clear();
            record_lines = 0;
        } else if context.seen_timestamp() {
            if record_lines != 0 {
                record.push(b'\n');
            }
            record.extend_from_slice(strip_line_ending(line));
            record_lines += 1;
        } else if format == BashHistoryFormat::Lines && complete_line {
            push(strip_line_ending(line));
        }
    }
    // The final newline can land before the rest of a multiline command.
    if record_lines == 1
        && complete_line
        && format != BashHistoryFormat::Unframed
        && context.tail_is_complete()
    {
        push(&record);
    }
}

fn complete_history_lines(raw: &str) -> impl Iterator<Item = &str> {
    // A file read during an append can end before the writer's newline.
    raw.split_inclusive('\n')
        .map_while(|line| line.strip_suffix('\n'))
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

pub(super) fn visit_zsh_history(
    raw: &[u8],
    mut emit: impl FnMut(&str),
) {
    let raw = mark_invalid_history_bytes(&decode_zsh_metafied(raw));
    let mut command = String::new();
    for line in complete_history_lines(&raw) {
        let line = if command.is_empty() {
            zsh_command_start(line)
        } else {
            line
        };
        if let Some(part) = line.strip_suffix('\\') {
            command.push_str(part);
            command.push('\n');
        } else {
            // Zsh adds a space after a final backslash so it cannot look
            // like a continuation. Its reader removes exactly that space.
            let line = line
                .strip_suffix(' ')
                .filter(|line| line.trim_end_matches(' ').ends_with('\\'))
                .unwrap_or(line);
            command.push_str(line);
            emit_history_command(&mut emit, &command);
            command.clear();
        }
    }
}

fn zsh_command_start(line: &str) -> &str {
    if line.starts_with("\\:") {
        return &line[1..];
    }
    line.strip_prefix(": ")
        .and_then(|line| {
            let (fields, command) = line.split_once(';')?;
            let (start, elapsed) = fields.split_once(':')?;
            start.parse::<i64>().ok()?;
            elapsed.parse::<i64>().ok()?;
            Some(command)
        })
        .unwrap_or(line)
}

pub(super) fn visit_powershell_history(
    raw: &[u8],
    mut emit: impl FnMut(&str),
) {
    let raw = mark_invalid_history_bytes(raw);
    let mut command = String::new();
    for line in complete_history_lines(&raw) {
        // PSReadLine adds exactly one marker before each embedded newline,
        // even if the command already ends that line with a backtick.
        if let Some(part) = line.strip_suffix('`') {
            command.push_str(part);
            command.push('\n');
        } else {
            command.push_str(line);
            emit_history_command(&mut emit, &command);
            command.clear();
        }
    }
}

pub(super) fn is_bash_timestamp(
    line: &[u8],
    marker: u8,
    format: BashHistoryFormat,
) -> bool {
    line.ends_with(b"\n")
        && strip_line_ending(line)
            .strip_prefix(&[marker])
            .is_some_and(|timestamp| {
                !timestamp.is_empty()
                    && timestamp.iter().all(u8::is_ascii_digit)
                    // Unframed files can contain numeric lines in command text.
                    // Look for the unpadded Unix seconds Bash could have written
                    // since it added timestamp support, rather than any number.
                    && (format != BashHistoryFormat::Unframed
                        || ((10..=19).contains(&timestamp.len()) && timestamp[0] != b'0'))
            })
}

fn emit_history_command(
    emit: &mut impl FnMut(&str),
    command: &str,
) {
    if command.contains('\0') {
        log::debug!("Skipping shell history record that cannot be represented as shell text");
        return;
    }
    if !command.trim().is_empty() {
        emit(command);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::env;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::process::Command;

    use super::*;
    use crate::complete_history_start;

    fn parse_bash_history(
        raw: &[u8],
        marker: u8,
        format: BashHistoryFormat,
    ) -> Vec<String> {
        let mut commands = Vec::new();
        visit_bash_history(raw, marker, format, |command| {
            commands.push(command.to_owned())
        });
        commands
    }

    fn parse_zsh_history(raw: impl AsRef<[u8]>) -> Vec<String> {
        let mut out = Vec::new();
        visit_zsh_history(raw.as_ref(), |command| out.push(command.to_owned()));
        out
    }

    fn parse_powershell_history(raw: impl AsRef<[u8]>) -> Vec<String> {
        let mut out = Vec::new();
        visit_powershell_history(raw.as_ref(), |command| out.push(command.to_owned()));
        out
    }

    #[test]
    fn malformed_records_do_not_turn_into_unicode_replacement_characters() {
        let bash = b"#1710000000\nprintf 'first\nfile-\xff'\n#1710000001\nprintf 'file-\xfe'\n#1710000002\nprintf 'file-\xef\xbf\xbd'\n";
        let zsh = b": 1710000000:0;printf 'first\\\nfile-\xff'\n: 1710000001:0;printf 'file-\xfe'\n: 1710000002:0;printf 'file-\xef\xbf\xbd'\n";
        assert_eq!(
            parse_bash_history(bash, b'#', BashHistoryFormat::Timestamped),
            ["printf 'file-\u{fffd}'"]
        );
        assert_eq!(parse_zsh_history(zsh), ["printf 'file-\u{fffd}'"]);
    }

    #[test]
    fn bash_history_preserves_framed_records_but_omits_ambiguous_multiline_tails() {
        let stamped = b"plain\n#1710000000\nfirst\nsecond\n#1710000001\nthird\n";
        let mixed = [stamped.as_slice(), b"plain tail one\nplain tail two\n"].concat();
        for (format, single_line_tail, multiline_tail) in [
            (
                BashHistoryFormat::Lines,
                &["plain", "first\nsecond", "third"][..],
                &["plain", "first\nsecond"][..],
            ),
            (
                BashHistoryFormat::Timestamped,
                &["first\nsecond", "third"][..],
                &["first\nsecond"][..],
            ),
            (
                BashHistoryFormat::Unframed,
                &["first\nsecond"][..],
                &["first\nsecond"][..],
            ),
        ] {
            assert_eq!(parse_bash_history(stamped, b'#', format), single_line_tail);
            assert_eq!(parse_bash_history(&mixed, b'#', format), multiline_tail);
        }
    }

    #[test]
    fn bash_line_mode_imports_unstamped_lines() {
        assert_eq!(
            parse_bash_history(b"plain one\nplain two\n", b'#', BashHistoryFormat::Lines),
            ["plain one", "plain two"]
        );
    }

    #[test]
    fn unframed_bash_history_does_not_offer_physical_lines() {
        let raw = b"echo old\ncat <<'EOF'\necho quoted text\nEOF\n\
                    if true; then\n  echo indented\nfi\nprintf 'one\necho quoted again\nlast'\n";
        assert!(parse_bash_history(raw, b'#', BashHistoryFormat::Unframed).is_empty());
        assert!(parse_bash_history(raw, b'#', BashHistoryFormat::Timestamped).is_empty());
        assert_eq!(
            parse_bash_history(
                b"echo unframed prefix\r\n;1700000000\r\nprintf 'one\r\ntwo'\r\n\
                  ;1700000001\r\necho final\r\n",
                b';',
                BashHistoryFormat::Unframed,
            ),
            ["printf 'one\ntwo'"]
        );
    }

    #[test]
    fn bash_numeric_comments_inside_compound_commands_are_not_timestamps() {
        let body = "#1700000000\necho skipped\n#1700000001";
        for (start, end) in [
            ("if false; then", "fi"),
            ("if false; then if true; then", "fi; fi"),
            ("time -p if false; then", "fi"),
            ("coproc child if false; then", "fi"),
            ("while false; do", "done"),
            ("while { false; }; do", "done"),
            ("for x in a b; do", "done"),
            ("for x in a b; do { :; }", "done"),
            ("for x in a b; {", "}"),
            ("for x\n{", "}"),
            ("for ((x=0;x<1;x++)) {", "}"),
            ("select x in a b; {", "}"),
            ("for x in a b; { for y in c d; {", "}; }"),
            ("for ((x=0;x<1;x++)) do if false; then", "fi; done"),
            ("case x in\n y)", ";;\nesac"),
            ("(", ")"),
            ("{", "}"),
            ("save() {", "}"),
            ("save ( ) {", "}"),
            ("save(\t )\n{", "}"),
            ("function save\n{", "}"),
            ("function save () {", "}"),
            ("function save ( \t ) {", "}"),
            ("cat <(case x in\n y)", ";;\nesac)"),
        ] {
            let command = format!("{start}\n{body}\n{end}");
            let next = "#1700000002\necho next\n#1700000003\necho last\n";
            let raw = format!("{command}\n{next}");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                ["echo next"],
                "{command}"
            );
            let stamped = format!("#1699999999\n{raw}");
            for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
                assert_eq!(
                    parse_bash_history(stamped.as_bytes(), b'#', format),
                    [command.as_str(), "echo next", "echo last"]
                );
            }
        }
    }

    #[test]
    fn bash_array_and_glob_with_spaces_do_not_hide_next_timestamp() {
        for command in ["values=( )", "values+=( )", "echo @( )"] {
            let raw = format!("#1700000000\n{command}\n#1700000001\necho next\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_redirections_do_not_treat_operands_as_reserved_words() {
        for command in [
            "> if printf hello",
            "<while printf hello",
            "> file if printf hello",
            "printf hello | >| case cat",
            "2>> for printf hello",
            "&>> until printf hello",
            "<<< select cat",
            "3<&0 <> if printf hello",
            "> \\\nif printf hello",
            "> 'multi\nline' if printf hello",
            "> \"$(\n#1700000000\nprintf if\n)\" printf hello",
        ] {
            let raw =
                format!("#1699999999\n{command}\n#1700000001\necho next\n#1700000002\necho last\n");
            for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    [command, "echo next", "echo last"],
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn bash_numeric_heredoc_payload_lines_are_not_timestamps() {
        for heredoc in [
            "cat <<'EOF'\n#123\necho example\n#456\nEOF",
            "cat <<'EOF'\n#1700000000\necho example\n#1700000001\nEOF",
            "cat <<$'EOF'\n#1700000000\necho example\n#1700000001\nEOF",
            "cat <<$\"EOF\"\n$EOF\n#1700000000\necho payload\n#1700000001\nEOF",
            "cat <<-$'\\x45\\117'\"F\"\n\t#1700000000\necho example\n#1700000001\n\tEOF",
            "cat <<$'EO\\u0046'\ncontinued\\\nEOF",
            "cat <<$'EOF\\0ignored'X\n#1700000000\necho example\n#1700000001\nEOFX",
            "cat <<-\"EO\"F\n\t#1700000000\n#1700000000\necho example\n#1700000001\n\tEOF",
            "cat <<\\A <<'B'\n#1700000000\nA\n#1700000001\necho example\n#1700000002\nB",
            "cat <<EOF\ncontinued\\\nEOF\n#1700000000\necho example\n#1700000001\nEO\\\nF",
        ] {
            let raw = format!("{heredoc}\n");
            let mixed =
                format!("#1700000000\necho earlier\n#1700000001\n{raw}#1700000002\necho final\n");
            for (format, expected) in [
                (BashHistoryFormat::Unframed, vec!["echo earlier", heredoc]),
                (
                    BashHistoryFormat::Timestamped,
                    vec!["echo earlier", heredoc, "echo final"],
                ),
            ] {
                assert!(parse_bash_history(raw.as_bytes(), b'#', format).is_empty());
                assert_eq!(parse_bash_history(mixed.as_bytes(), b'#', format), expected);
            }
        }
        let mixed = b"cat <<EOF\n#1700000000\necho payload\n#1700000001\nEOF\n\
                      #1700000002\necho real\n#1700000003\necho last\n";
        assert_eq!(
            parse_bash_history(mixed, b'#', BashHistoryFormat::Unframed),
            ["echo real"]
        );
        assert_eq!(
            parse_bash_history(
                b"#123\necho earlier\n#456\necho final\n",
                b'#',
                BashHistoryFormat::Timestamped,
            ),
            ["echo earlier", "echo final"]
        );
    }

    #[test]
    fn bash_numeric_lines_inside_command_substitutions_are_not_timestamps() {
        for command in [
            r#"printf '%s\n' "$(printf '%s' "first
#1700000000
echo payload
#1700000001
last")""#,
            r#"printf '%s\n' "$(printf '%s' "$(printf '%s' 'first
#1700000000
echo payload
#1700000001
last')")""#,
            r#"printf '%s\n' "$( (cat <<$'EOF'
#1700000000
echo payload
#1700000001
EOF
); printf '%s' "last")""#,
            "printf '%s\\n' $(\n#1700000000\necho payload\n#1700000001\n)",
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next", "echo last"]
            );
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_arithmetic_substitutions_preserve_history_boundaries() {
        for command in [
            "echo $(( $(grep -c '(' file) + 1 ))",
            r#"echo "$(( $(: ")"; printf 1) + 1 ))""#,
            r#"echo "${x:-$(( $(: ')'; printf 1) + 1 ))}""#,
            "(( x = $(: '('; printf 1) + 1 ))",
            "echo $(( $(( 1 + $(\n#1700000000\n: '('; printf 1\n) )) + 1 ))",
            "printf '%s' $((1))#suffix |\n#1700000000\ncat",
            "echo $[1 << 2]",
            r#"echo "$[array[1 << 2] << $[1 << 1]]""#,
            "echo $[1 + $(\n#1700000000\nprintf 1\n) << 2]",
            r#"echo "$[1 << 2]" && cat <<EOF
#1700000000
EOF"#,
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next", "echo last"]
            );
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_array_subscripts_do_not_start_heredocs() {
        for command in [
            "arr[1<<2]=foo",
            "a[0]=one b[1<<2]=two",
            "a='one two' b[0]=two c[1<<2]+=three",
            "a+=(one) b=() c[1<<2]=two",
            "arr[other[1<<2]]=foo",
            "arr[1 + $(\n#1700000000\nprintf 1\n) << 2]=foo",
            "arr[1<<2]=foo cat <<EOF\n#1700000000\nEOF",
            "echo arr[1<<EOF\n#1700000000\nEOF",
            "a[0]=one echo arr[1<<EOF\n#1700000000\nEOF",
            "a[1<<2] b[1<<EOF\n#1700000000\nEOF",
        ] {
            let raw = format!("#1700000001\n{command}\n#1700000002\necho next\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next"],
                "{command}"
            );
        }
    }

    #[test]
    fn bash_numeric_lines_inside_parameter_expansions_are_not_timestamps() {
        for command in [
            r#"printf '%s\n' "${x:-"first
#1700000000
echo payload
#1700000001
last"}""#,
            r#"printf '%s\n' "${x:-${y:-"first}
#1700000000
echo payload
#1700000001
last"}}""#,
            r#"printf '%s\n' "${x:-first
#1700000000
echo payload
#1700000001
last}""#,
            r#"printf '%s\n' "${x:-$(printf '%s' "first
#1700000000
echo payload
#1700000001
last")}""#,
        ] {
            let raw =
                format!("#1700000002\n{command}\n#1700000003\necho next\n#1700000004\necho last\n");
            for format in [BashHistoryFormat::Lines, BashHistoryFormat::Timestamped] {
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    [command, "echo next", "echo last"]
                );
            }
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command, "echo next"]
            );
        }
    }

    #[test]
    fn bash_history_skips_lexically_incomplete_stamped_tails() {
        for format in [BashHistoryFormat::Timestamped, BashHistoryFormat::Lines] {
            for incomplete in [
                "cat <<EOF",
                "cat <<$'EOF'",
                "cat <<",
                "printf 'first",
                "printf \"first",
                "printf '%s' \"$(echo first",
                r#"printf '%s' "${x:-"first""#,
                "echo first\\",
                "echo value |",
                "echo value |& \t",
                "echo value | # more to come",
                "echo value ||",
                "echo one &&",
                "echo one && \t# more to come",
            ] {
                let raw = format!("#1710000000\necho earlier\n#1710000001\n{incomplete}\n");
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    ["echo earlier"],
                    "{incomplete}"
                );
            }
            for complete in [
                r#"printf '%s' "$(printf '%s' "first")""#,
                r#"printf '%s' "${x:-"first"}""#,
                r#"printf '%s' "$${""#,
                r"printf '%s' '$('",
                r"echo \$\(first",
                "echo $((1 << 3))",
                "echo ok # cat <<EOF",
                "cat <<<EOF",
                "echo value | cat",
                "echo value |& cat",
                "echo value >| file",
                "echo value # |",
                "echo 'value |'",
                "echo if then fi",
                "'if' false",
                "items=(if then fi)",
                "items=()",
                "[[ a == a ]] && ((1+1))",
                "echo one &",
                "echo one && echo two",
                "echo 'one &&'",
                "echo one >&2",
                r"echo value \|",
            ] {
                let raw = format!("#1710000000\necho earlier\n#1710000001\n{complete}\n");
                assert_eq!(
                    parse_bash_history(raw.as_bytes(), b'#', format),
                    ["echo earlier", complete]
                );
            }
            assert_eq!(
                parse_bash_history(
                    b"#1710000000\necho value |\ncat\n#1710000001\necho final\n",
                    b'#',
                    format,
                ),
                ["echo value |\ncat", "echo final"]
            );
            assert_eq!(
                parse_bash_history(
                    b"#1700000000\necho one &&\n#1700000001\necho two\n\
                      #1700000002\necho final\n",
                    b'#',
                    format,
                ),
                ["echo one &&\n#1700000001\necho two", "echo final"]
            );
        }
    }

    #[test]
    fn bash_numeric_ansi_c_quote_lines_are_not_timestamps() {
        let ansi_c = r"printf $'it\'s
#1700000000
echo payload
#1700000001
last'";
        let single = r"printf 'literal\'";
        let raw =
            format!("#1700000002\n{ansi_c}\n#1700000003\n{single}\n#1700000004\necho final\n");
        assert_eq!(
            parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
            [ansi_c, single, "echo final"]
        );
        assert_eq!(
            parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
            [ansi_c, single]
        );
    }

    #[test]
    fn bash_history_does_not_treat_a_partial_line_as_a_record_boundary() {
        for format in [
            BashHistoryFormat::Lines,
            BashHistoryFormat::Timestamped,
            BashHistoryFormat::Unframed,
        ] {
            assert!(parse_bash_history(b"#1710000000\nprintf 'one\ntw", b'#', format).is_empty());
            assert!(parse_bash_history(b"#1710000000\necho partial", b'#', format).is_empty());
            assert!(
                parse_bash_history(b"#1710000000\nprintf 'one\ntwo'\n#1710000001", b'#', format)
                    .is_empty()
            );
        }
        assert_eq!(
            parse_bash_history(b"echo complete\necho par", b'#', BashHistoryFormat::Lines),
            ["echo complete"]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_written_unframed_multiline_commands_do_not_add_history_entries() {
        let path = env::temp_dir().join(format!("term41-bash-heredoc-{}", std::process::id()));
        let script = r#"
            {
                unset HISTFILE HISTCONTROL HISTIGNORE
                HISTSIZE=100
                set -o history
                history -c
                shopt -s cmdhist lithist
                histchars='!^#'
                HISTTIMEFORMAT='%s '
                history -s $'printf "first\nsecond"'
                history -s 'echo last timestamped'
                history -a "$1" || exit
                unset HISTTIMEFORMAT
                history -s "$2"
                history -a "$1"
            }
        "#;
        for command in [
            "cat <<EOF\n#1700000000\necho example\n#1700000001\nEOF",
            "if false; then\n#1700000000\necho skipped\n#1700000001\nfi",
            "save ( ) {\n#1700000000\necho skipped\n#1700000001\n}",
        ] {
            let output = Command::new("bash")
                .args(["--noprofile", "--norc", "-c", script, "bash"])
                .arg(&path)
                .arg(command)
                .env_remove("BASH_ENV")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let raw = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert!(raw.ends_with(format!("{command}\n").as_bytes()));
            assert_eq!(
                parse_bash_history(&raw, b'#', BashHistoryFormat::Unframed),
                ["printf \"first\nsecond\""]
            );
        }
    }

    #[test]
    fn parses_bash_history_with_optional_timestamps() {
        assert_eq!(
            parse_bash_history(
                b"cargo check\n#1710000000\ncargo test\n",
                b'#',
                BashHistoryFormat::Lines
            ),
            ["cargo check", "cargo test"]
        );
    }

    #[test]
    fn timestamps_delimit_multiline_bash_entries() {
        assert_eq!(
            parse_bash_history(
                b"old\n#1710000000\nfor x in a b; do\n\n  echo \
                  \"$x\"\ndone\n#1710000001\nnext\n#1710000002\n",
                b'#',
                BashHistoryFormat::Lines,
            ),
            ["old", "for x in a b; do\n\n  echo \"$x\"\ndone", "next"]
        );
    }

    #[test]
    fn parses_zsh_extended_and_plain_history() {
        assert_eq!(
            parse_zsh_history(
                ": 1710000000:0;cargo check\ncargo test\n: not a timestamp; echo plain\n: \
                 1710000000:; echo missing\n: 1710000000:bad; echo invalid\n\\: 1710000000:0;echo \
                 escaped\n: -1:-2;echo signed\n"
            ),
            [
                "cargo check",
                "cargo test",
                ": not a timestamp; echo plain",
                ": 1710000000:; echo missing",
                ": 1710000000:bad; echo invalid",
                ": 1710000000:0;echo escaped",
                "echo signed",
            ]
        );
    }

    #[test]
    fn zsh_recovers_after_a_dangling_meta_escape() {
        for newline in [b"\n".as_slice(), b"\r\n"] {
            let raw = [
                b"before\nbad \x83",
                newline,
                b": 1710000000:0;print caf\xc3\xa9 \xf0\x83\xbf\x83\xac\xbf\n\
                  bad multiline\\\nlast \x83",
                newline,
                b"after\nincomplete \x83",
            ]
            .concat();
            assert_eq!(
                parse_zsh_history(&raw),
                ["before", "print caf\u{e9} \u{1f33f}", "after"]
            );
        }
    }

    #[test]
    fn zsh_final_backslash_keeps_only_the_original_spaces() {
        let raw = concat!(
            ": 1796692806:0;echo final \\\x20\n",
            ": 1796692806:0;echo literal \\\x20\x20\x20\n",
            ": 1796692806:0;next\n",
        );
        assert_eq!(
            parse_zsh_history(raw),
            ["echo final \\", "echo literal \\  ", "next"]
        );
    }

    #[test]
    fn zsh_imports_appended_records_only_after_the_final_newline() {
        let first = "prior\n";
        for (record, command) in [
            ("echo next\n", "echo next"),
            (
                ": 1710000000:0;print one \\\\\n two\\\n\n",
                "print one \\\n two\n",
            ),
            (": 1710000000:0;echo final \\ \n", "echo final \\"),
        ] {
            for end in 0..record.len() {
                let raw = format!("{first}{}", &record[..end]);
                assert_eq!(parse_zsh_history(&raw), ["prior"], "{raw:?}");
            }
            assert_eq!(
                parse_zsh_history(format!("{first}{record}")),
                ["prior", command]
            );
        }
    }

    #[test]
    fn parses_powershell_psreadline_history() {
        assert_eq!(
            parse_powershell_history("Get-ChildItem\r\ncargo test  \r\n\n"),
            ["Get-ChildItem", "cargo test  "]
        );
        for newline in ["\n", "\r\n"] {
            let raw = ["Get-Date`", "Get-Location", "echo next` ", "unfinished`"].join(newline);
            assert_eq!(
                parse_powershell_history(&raw),
                ["Get-Date\nGet-Location", "echo next` "]
            );
        }
    }

    #[test]
    fn powershell_imports_appended_records_only_after_the_final_newline() {
        for newline in ["\n", "\r\n"] {
            // WriteLine uses the platform newline, but embedded newlines are
            // LF.
            let first = format!("prior{newline}");
            for (body, command) in [
                ("Get-Date", "Get-Date"),
                ("Get-Date``\nGet-Location", "Get-Date`\nGet-Location"),
            ] {
                let record = format!("{body}{newline}");
                for end in 0..record.len() {
                    let raw = format!("{first}{}", &record[..end]);
                    assert_eq!(parse_powershell_history(&raw), ["prior"], "{raw:?}");
                }
                assert_eq!(
                    parse_powershell_history(format!("{first}{record}")),
                    ["prior", command]
                );
            }
        }
    }

    #[test]
    fn powershell_skips_a_damaged_record_including_its_continuations() {
        let raw = b"before\r\nbad \xff`\r\ncontinuation`\r\nlast\r\nafter \xef\xbf\xbd\r\n";
        assert_eq!(parse_powershell_history(raw), ["before", "after \u{fffd}"]);
    }

    #[test]
    fn capped_powershell_history_skips_every_partial_record_boundary() {
        for newline in ["\n", "\r\n"] {
            let first = ["Get-Date``", "Get-Location", ""].join(newline);
            let next = format!("next{newline}");
            let raw = format!("{first}{next}");
            assert_eq!(
                parse_powershell_history(&raw),
                ["Get-Date`\nGet-Location", "next"]
            );
            // Include a cutoff exactly at the start of the continuation,
            // where the marker and the newline are both before the cutoff.
            for cutoff in 1..=first.len() {
                let read_from = cutoff.saturating_sub(3);
                let tail = &raw.as_bytes()[read_from..];
                let start = complete_history_start(tail, cutoff - read_from, Some(b'`'));
                assert_eq!(&tail[start..], next.as_bytes(), "cutoff {cutoff}");
            }
        }
    }
}
