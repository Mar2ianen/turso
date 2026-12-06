# WAL fsync-error model correction — research

This model change is separate from T16 storage implementation. It keeps dirty WAL obligations and the pending truncation state after a failed sync, so later successful sync can retry. The branch depends on `quint-wal-model` (`98b7a7f38d5ae390fc97d89315903be84ba1fadf`), whose parent is model base `556cd738c063d0aca53fc4745d0f6cbe13d70807`. Verification logs are preserved; they are bounded/model checks, not a claim of exhaustive verification.
