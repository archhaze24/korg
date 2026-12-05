# Check: keeping one library

Source and destination can be your whole FLAC and Opus libraries. A `korg run` after adding an album encodes only
that album, scans ReplayGain only there, and leaves every other file untouched.

Changes to tracks of albums that are already encoded are not picked up by `korg run`: it skips every album whose
destination folder exists. Covers and lyrics are, since they are copied on every run. After retagging or replacing
tracks, run `korg check --fix`, then `korg run`.

## `korg check`

It only reports and changes nothing. It reads the tags of every track in both libraries and lists:

- tracks missing in the destination;
- destination tracks without a source track ("extra"). A track renamed in Picard shows up as one missing and one
  extra;
- FLACs with new tags;
- FLACs with new audio: the duration differs from the Opus file by more than 0.1 s. A new rip of the same length is
  not noticed; delete its Opus file;
- MP3s changed since they were copied;
- `.lrc` files whose source `.lrc` is gone;
- destination folders without a source album.

## `korg check --fix`

- copies new tags into the Opus files without encoding them again, so their ReplayGain stays valid;
- deletes the extra tracks and such `.lrc` files;
- marks albums with missing tracks or new audio as unfinished (the `.korg-incomplete` file from
  [encode](encode.md)), so the next `korg run` encodes just those tracks.

A renamed album folder is a new album to korg: it is encoded again, and `korg check` reports the old destination
folder as having no source album. Delete such folders by hand; korg never deletes albums.
