# Lyrics

`korg lyrics` (step 2 of `korg run`) saves synced lyrics from [LRCLIB](https://lrclib.net) as an `.lrc` file next to
each FLAC or MP3 in the source. Players that read `.lrc` files show them line by line, in time with the music.

## Finding a match

LRCLIB is asked by title, artist, album and duration first, then by title and artist only. A result matches when:

- the title and the artist are the same, ignoring case and punctuation. The first credited artist is enough, so
  "A feat. B" matches "A" or "A/B", and LRCLIB is also searched for the first artist alone;
- the duration is within 2 seconds.

Among matches the closest duration wins; the album only breaks ties.

## What is saved

korg keeps an existing `.lrc` with timestamps. It removes an untimed UTF-8 file before lookup, even if LRCLIB
has no match. Back up any plain text you want to keep. A link or unreadable file produces an error.
The [`fetch` command](machine.md) keeps existing files, including untimed lyrics.

## Repeated runs

A track LRCLIB had nothing for is looked up again only after 7 days, so repeated runs stay fast but still pick up
lyrics added later. `--lyrics-retry-days N` changes the wait. Use `0` to retry missing lyrics on every run.

A request that gets no answer within 8 seconds fails without retries (`--lyrics-timeout SECS`). Without network,
or with LRCLIB down, the step stops after 5 failed lookups in a row and reports one error; the next run looks the
remaining tracks up.

## In the destination

The encode step copies `.lrc` files next to the Opus files on every run. An `.lrc` whose source `.lrc` is gone is
reported by `korg check` and deleted by `korg check --fix` (see [check](check.md)).
