# portable-pty 0.9.0

This is the MIT-licensed source from the `portable-pty` 0.9.0 release. The application uses a local
copy so native spawn keeps an explicit working directory even if it becomes unavailable after
validation. The command builder also resolves explicit relative executable paths and relative `PATH`
entries against the child directory.
