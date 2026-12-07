# Making the demo video

1. Start the demo (`../start-demo.sh`, two people) and note the two window ids.
2. Record both windows while you drive them:
   `./record.sh <alice_window_id> <bob_window_id> <take folder>`; stop it with
   `touch <take folder>/STOP`.
3. Speak the lines: `narrate.py <voice> <speed> <out folder>` reads
   `lines.txt` (one line per scene) from the folder it runs in and writes
   `n1.wav`, `n2.wav`, ... It uses the open Kokoro voice model
   (`pip install kokoro-onnx soundfile` on Python 3.12, plus
   `kokoro-v1.0.onnx` and `voices-v1.0.bin` from the kokoro-onnx releases, in
   a `model/` folder beside it). The December 2026 video used the voice
   `af_heart` at speed 0.92.
4. Cut it: `compose3.py <take folder> <voice folder> <scenes.json> <out.mp4>`.
   Each scene names its narration file, a caption, and one or two views: a
   part of Alice's (`a`) or Bob's (`b`) window between two moments of the
   take, a still picture, or a title card. `demo-3min-scenes.json` and
   `demo-3min-lines.txt` are the ones used for the 3-minute demo.

`compose.py` is the older two-window composer.
