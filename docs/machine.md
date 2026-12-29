# Running korg from another app

Create a private writable directory outside the music folders for each concurrent job.

```sh
korg --machine-v1 "$HOME/.korg-job" run --source ./incoming --dest ./encoded --dry-run
korg --machine-v1 "$HOME/.korg-job" fetch --root ./encoded --artist Example --album Sample --title First --duration-ms 90000
```

The preview makes no music changes. The second example assumes an existing encoded library. It searches FLAC, MP3 and Opus tags for one exact match within one second of the duration and sends track metadata to LRCLIB for missing synced lyrics. Add `--whole-album` to include tracks in that folder with the same album title. Existing .lrc files are kept.

If you sync these albums with `check --fix`, fetch into the source and run `korg encode` to copy the lyrics.
In matched albums, `check --fix` deletes lyrics that exist only in the destination, including those saved by `fetch`.

To select one file even when tags are duplicated, set `--root` to its parent folder and add `--file` with the full canonical path. Keep the tag and duration arguments so korg can check the selection. Hidden files, symbolic links and `--whole-album` are unsupported in this mode.

```sh
korg --machine-v1 "$HOME/.korg-job" fetch --root "$HOME/encoded" --file "$HOME/encoded/First.opus" --artist Example --album Sample --title First --duration-ms 90000
```

Read one JSON object per stdout line or read the latest snapshot from `status.json` in the job directory. Keep draining stdout or redirect it to the null device. Human output goes to stderr.

Match the numeric `pid` to your child process and check that the run `id` changed. A concurrent start in the same directory fails immediately and leaves the previous snapshot in place.

Each snapshot has numeric `version` 1, a unique string `id` and a `status` of `running`, `done`, `failed` or `cancelled`. The string `event` identifies the latest change. Read its text in `message`. The latest `plan`, `warning` and `error` start as empty strings. Ignore unknown fields and events.

With `run --cd-quality`, the `cd_flacs` event sets the numeric field `cd_flacs` to the number of source files selected for replacement. It includes previously imported tracks. The same count appears in a preview. An absent field means the count is unknown. Check the final status for errors.

Success exits with 0. For a completed lookup, `fetch` gives integer counts `saved`, `kept` and `unavailable`. Otherwise it is null. Exit 1 means a failed check, pipeline errors or no unique local match. Exit 2 includes invalid arguments, startup and request failures.

`fetch.track` gives the matched audio path and `fetch.outcome` names its counter even for an album lookup. Replace the extension with `.lrc` to read the lyrics. An unavailable track has no synced result (exit 0). Retry later.

Write the running ID to `cancel` in that directory to stop a pipeline or fetch. Old IDs are ignored. korg stops active encoders and gives rsgain time to finish writing tags. A network request may finish first. Wait for exit code 130 before starting a replacement job. Completed writes stay in place.

korg holds an exclusive Rust `File::try_lock` on `job.lock` (flock on Linux and macOS). A running snapshot without a held lock indicates interruption.
