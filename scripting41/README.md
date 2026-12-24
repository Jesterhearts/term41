# Lua script limits

Each script runtime selects up to eight `.lua` entries from its configured script directory. It
selects entries in script name order, without looking at their contents or following symlinks. An
entry that cannot run can still take a slot. The runtime logs how many entries it skipped. Remove or
rename an earlier entry and reload the configuration to admit a later one.

Each script runs in its own worker process. The eight-script limit caps the selected scripts' Lua
heaps at 128 MiB in total (16 MiB per worker), plus process and source storage. Source files can be
up to 1 MiB each, and discovery uses up to four concurrent reads per runtime. On reload, workers
from the previous selection may still be shutting down when their replacements start.

Title and status changes take effect only after the Lua `update()` function succeeds. When it fails,
the runtime reports the error and keeps the last successful reply associated with its original
input.
