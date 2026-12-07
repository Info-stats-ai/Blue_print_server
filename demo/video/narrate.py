import sys, soundfile as sf, numpy as np
from kokoro_onnx import Kokoro
voice, speed, out = sys.argv[1], float(sys.argv[2]), sys.argv[3]
k = Kokoro("model/kokoro-v1.0.onnx", "model/voices-v1.0.bin")
total = 0
for n, line in enumerate(open("lines.txt").read().strip().split("\n"), 1):
    samples, rate = k.create(line, voice=voice, speed=speed, lang="en-us")
    sf.write(f"{out}/n{n}.wav", samples, rate)
    total += len(samples) / rate
    print(n, round(len(samples) / rate, 2), "s", len(line.split()), "words")
print("speech in all:", round(total, 1), "s")
