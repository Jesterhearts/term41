use crate::BashHistoryFormat;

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

/// Parse Bash history using GNU Bash's own timestamp framing rule
/// (`histfile.c::read_history_range`): lines matching `<marker><digits>`
/// delimit records without attempting to parse Bash grammar.
///
/// Intentional tradeoff: a literal timestamp-shaped line inside a multiline
/// command (heredoc, quote, or compound body) splits the entry just as Bash's
/// own `history -r` does. In exchange, the importer never gets stuck in a
/// mismatched lexical state (such as `$((1 << 3 + 1))` or nested `"$(...)"`)
/// that would swallow all following history entries.
pub(super) fn visit_bash_history(
    raw: &[u8],
    marker: u8,
    format: BashHistoryFormat,
    mut emit: impl FnMut(&str),
) {
    let mut push = |record: &[u8]| {
        if let Ok(command) = std::str::from_utf8(record) {
            emit_history_command(&mut emit, command);
        }
    };
    let mut seen_timestamp = false;
    let mut record = Vec::new();
    let mut record_lines = 0;
    let mut complete_line = false;
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        complete_line = line.ends_with(b"\n");
        if is_bash_timestamp(line, marker, format) {
            push(&record);
            record.clear();
            record_lines = 0;
            seen_timestamp = true;
        } else if seen_timestamp {
            if record_lines != 0 {
                record.push(b'\n');
            }
            record.extend_from_slice(strip_line_ending(line));
            record_lines += 1;
        } else if format == BashHistoryFormat::Lines && complete_line {
            push(strip_line_ending(line));
        }
    }
    // In Timestamped and Lines modes, emit a complete single-line final record
    // directly without running a Bash grammar parser to guess whether an
    // external append is mid-multiline command. GNU Bash writes each entry
    // contiguously in `history_do_write()`, and avoiding a partial Bash parser
    // prevents valid recent commands with nested quotes or substitutions
    // (such as `echo "$(printf '%s' '"')"`) from being falsely discarded.
    // Multi-line final records without a following timestamp remain omitted so
    // an unframed trailing fragment or an unstamped command appended after
    // `unset HISTTIMEFORMAT` is not emitted as part of the last stamped entry.
    if record_lines == 1 && complete_line && format != BashHistoryFormat::Unframed {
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
    fn bash_multiline_commands_with_quotes_heredocs_and_arithmetic_preserve_boundaries() {
        for command in [
            "cat <<'EOF'\nhello world\nEOF",
            "echo $((1 << 3 + 1))",
            "arr[1<<2]=foo",
            r#"printf '%s' "$(printf '%s' "first")""#,
            r#"echo "$(printf '%s' '"')""#,
            "printf 'line one\nline two'",
        ] {
            let raw = format!("#1700000000\n{command}\n#1700000001\necho next\n");
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Timestamped),
                [command, "echo next"],
                "{command}"
            );
            assert_eq!(
                parse_bash_history(raw.as_bytes(), b'#', BashHistoryFormat::Unframed),
                [command],
                "{command}"
            );
        }
        assert_eq!(
            parse_bash_history(
                b"#1700000000\necho \"$(printf '%s' '\"')\"\n",
                b'#',
                BashHistoryFormat::Timestamped,
            ),
            [r#"echo "$(printf '%s' '"')""#]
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
            "cat <<EOF\nhello world\nEOF",
            "printf '%s\\n' 'first\nsecond\nlast'",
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
