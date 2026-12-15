# Panel feed

The panel feed fills a section of the centre panel's calendar column with a few cards and, optionally, a graph of the selected card's recent history. A script you write supplies the data: room temperatures, a weather station, CI status, anything that fits in a label and a value.

nosh knows nothing about where the data comes from. Without a configured script the section does not exist, and nosh starts nothing.

## Configuration

```toml
# ~/.config/nosh/config.toml
[panel_feed]
command = ["feeds/rooms.py", "--verbose"]
```

`command` is the program and its arguments. The program resolves like this:

- `~/…` is relative to your home directory.
- A path with a `/` that does not start with one is relative to `~/.config/nosh`.
- A bare name is looked up on `PATH`.

The script runs with `~/.config/nosh` as its working directory. The config is read at startup, so restart nosh after changing it.

## Lifecycle

nosh starts the script once at startup and keeps it running. The script owns its own timing: it decides when to fetch, how to debounce, and what to cache.

If the script exits or its stdout closes, the section shows its "not available" state and nosh starts the script again after a delay. The delay starts at a second and doubles up to a minute; it resets after a run that printed a valid snapshot and lasted at least ten seconds. When nosh shuts down it closes the script's stdin and sends SIGTERM to the script's process group, waits half a second, then kills the group. If nosh dies without shutting down (a crash, `kill -9`), the kernel sends SIGTERM to the script itself, but not to what it started; a script that starts helpers should end them on SIGTERM.

The script runs in its own process group. When it exits, or nosh stops it, nosh kills that group, so anything the script started in the background (a `sleep`, a monitor in a pipeline) ends with it. A helper that must outlive the script has to leave the group, for example with `setsid`.

## Input: panel state

nosh writes one word per line to the script's stdin:

| Line    | Meaning                     |
| ------- | --------------------------- |
| `open`  | the centre panel is visible |
| `close` | the centre panel is hidden  |

The current state is written as soon as the script starts, so the first line is usually `close`. A script that only needs fresh data while someone is looking can poll between `open` and `close` and sleep otherwise.

Ignore lines you do not recognise; later versions of nosh may send more. End of input means nosh is shutting down. A script that never reads stdin is fine: nosh writes only the latest state and never waits for the script to read it.

## Output: snapshots

Every line the script prints on stdout is one complete JSON snapshot that replaces the previous one. Print a new snapshot whenever something changes; nosh drops a snapshot that is identical to the last one, so repeating yourself is harmless. nosh passes on at most one snapshot every 150 ms; when several arrive faster, only the latest is shown. Output printed just before the script exits is still read.

Flush stdout after each line. Python buffers a piped stdout, so use `print(..., flush=True)`.

```json
{
  "title": "Temperature",
  "unit": "°",
  "window": 3600,
  "message": "Not Available",
  "cards": [
    {
      "id": "1",
      "label": "Bedroom",
      "value": "19.7°",
      "tooltip": "Bedroom: 19.73 °C",
      "history": [[1797241202, 19.6], [1797241262, 19.7]]
    }
  ]
}
```

| Field     | Type   | Default         | Meaning                                                    |
| --------- | ------ | --------------- | ---------------------------------------------------------- |
| `title`   | string | none            | section heading; hidden when missing                       |
| `unit`    | string | `""`            | appended to the graph's scale labels                       |
| `window`  | number | `3600`          | seconds of history the graph shows, ending at now          |
| `message` | string | `Not Available` | shown in place of the cards when `cards` is empty          |
| `cards`   | array  | `[]`            | the cards, in display order; the panel shows the first three |

Each card:

| Field     | Type             | Default          | Meaning                                                  |
| --------- | ---------------- | ---------------- | -------------------------------------------------------- |
| `label`   | string           | required         | the small heading                                        |
| `value`   | string or number | required         | the large text, shown as given; format it in the script  |
| `id`      | string or number | the label        | keeps the card selected across snapshots                 |
| `tooltip` | string           | `label: value`   | hover text                                               |
| `history` | array            | `[]`             | `[unix seconds, value]` pairs for the graph, in any order |

The graph appears when at least one card has history. Clicking a card selects it for the graph; the first card is selected otherwise. Points older than `window` are not drawn, so the script can send a little extra without trimming exactly.

Unknown fields are ignored. A line that is not a valid snapshot is logged and skipped. To keep a misbehaving script from hurting the shell, nosh caps lines at 1 MiB, cards at 8, history at 4096 points per card, and text fields at 64 characters, and clamps `window` between a minute and a week.

## Logging

Whatever the script prints on stderr goes to nosh's log under the `nosh_core::panel_feed::script` target. Lines longer than 2 KiB are cut short, and at most 50 lines per 10 seconds are logged; the rest are counted and reported as suppressed. With the user service:

```bash
journalctl --user -u nosh -f
```

## Example

[`examples/feeds/thermal.sh`](examples/feeds/thermal.sh) shows the thermal zones and polls them every five seconds while the panel is open.

## Styling

| Class                      | Element                                   |
| -------------------------- | ----------------------------------------- |
| `.FeedSection`             | the whole section                         |
| `.FeedRow`                 | the row of cards                          |
| `.FeedCard`, `.selected`   | one card, and the card shown in the graph |
| `.FeedName`, `.FeedValue`  | a card's label and value                  |
| `.FeedGraph`               | the graph box                             |
| `.FeedGraphLine`           | the line; its `color` sets the line colour |
| `.FeedGraphLabel`          | the scale labels                          |
| `.FeedEmpty`               | the "not available" and "no readings" text |
