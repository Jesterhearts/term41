# selftest41

Run `cargo run -p selftest41` in the terminal you want to test. Use the arrow keys or `j` and `k` to
select a program, then press Enter. Press `r` in the menu to repeat the capability probe. The
original tests come first, followed by the extended tests from Application Keys to Window Reports.
Use End to jump to the last test.

For the full menu, open a fresh terminal and run:

```sh
cargo run -p selftest41 -- --disposable-terminal
```

This allows tests that reset the terminal, change the primary screen or alter persistent settings.
Select Clipboard Write only if you want to replace the clipboard with `selftest41`. OSC & Shell
Integration requests and displays clipboard data. Clipboard access, host resize, macros and DEC user
keys still depend on terminal permissions.

Follow the on-screen instructions. Live tests show escaped input bytes on Unix and decoded events on
other platforms. Press `q` to leave a live test. For Window Reports, resize the terminal and switch
tabs. For Shell Marks, try prompt navigation. For Kitty Keyboard, try holding and releasing a key.

Images and media use embedded data. Inline Media shows a red JPEG and, with `oxideav` enabled in
term41, red, green and blue frames in six formats. The tests do not request downloads, uploads or
local image reads.

Run `cargo test -p selftest41` to check the menu, terminal input, cleanup, reports and image
handling. The visual tests still need a person to check the displayed result.

On Windows, run the console mode regression test from a fresh interactive Windows console with
cooked input. Do not redirect the test's input or output:

```powershell
cargo test -p selftest41 --lib -- terminal_io::windows_session_restores_cooked_input --exact --ignored --nocapture
```
