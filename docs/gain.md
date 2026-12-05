# Gain

`korg gain` (step 4 of `korg run`) writes ReplayGain tags with [rsgain](https://github.com/complexlogic/rsgain), so
players can play every album at the same loudness.

## What runs

```sh
rsgain easy -m MAX -S <source>
rsgain easy -m MAX -S -p opus <destination>
```

`-m MAX` lets rsgain use all CPU cores. The second command runs even if the first fails. `-S` skips folders whose tracks all have ReplayGain tags already,
so after adding an album only that album is scanned and the rest of the library is not touched. `--rescan-gain`
scans everything again, for example after changing the preset.

This needs rsgain 3.1 or newer and a preset named `opus` ([Requirements](../README.md#requirements));
`korg doctor` checks both.

## Long paths and `korg restore-names`

Albums whose paths were too long for `opusenc` (see [encode](encode.md)) are renamed to short names in both
libraries for the rsgain run and renamed back afterwards. The renames are recorded in `renames.json` in the state
folder ([state](state.md)); Ctrl+C and errors restore them.

After a crash the record stays, and the next run refuses to start until `korg restore-names` has put the names
back. Only one gain step runs at a time, across all libraries: a second korg with the gain step stops at once
without changing anything.
