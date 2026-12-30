# Files that stay on their computer

A second Drive on a computer shows folders of it without ever giving the
files away: they are listed, found and played from everywhere, streamed
from that computer as they are played, and stored nowhere else.

```sh
export DRIVE_STAY_HOME=1
D="--dir $HOME/.local/share/drive-stay-home"
drive $D sign-in --node wss://drive.example.com/sync --space NAME
drive $D join    --node wss://drive.example.com/sync --space NAME --name "Studio (stays here)"
drive $D location add "Mixes" /mnt/audio/Mixes
drive $D serve --stay-home
```

It has a folder (`--dir`) of its own, beside the ordinary agent's. The
first command that opens it as such writes that into its `config.json`;
from then on it is one, with or without the flag. A folder that has been an
ordinary Drive's is refused.

**What goes to the node:** each file's name, size, date and content key (the
index), a small picture (`thumb-256`), a waveform (`peaks`), and the bytes
being played, passed on. While the computer is off, the files are listed
and cannot be opened.

**What does not run:** working copies, file rules, mirrors, placement,
backups, storages, sites, files for apps, build caches, syncing documents
with other devices, a server. Commands for them are refused.

**Which folders:** those `location add` was given on this computer, or the
list in `DRIVE_STAY_HOME_ROOTS` (full paths, colons between). It is not in
the registry: another device can hide a folder, not open one. A folder
inside one of them can be made a location from the app.

**Which node:** one whose `GET /status` names the capability `stay-home`.
It is asked before the first connection, again after every reconnect, and
before each index is published. Until it has answered, nothing is.
Files are answered as `Browsed::StreamOnly`, which an older node cannot
read. The iroh endpoint lets in the endpoint `/status` names, and none of
the space's other devices.
