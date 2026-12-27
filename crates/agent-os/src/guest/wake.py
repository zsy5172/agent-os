#!/usr/bin/env python3
"""唤醒词：平时只在本机听麦克风，听到唤醒词就执行 agent call，让用户直接说话，挂断后接着听。

准备（只做一次，内存占用约 130 MB，ARM64 开发板也能用）：
  apt-get install -y alsa-utils python3-venv bzip2 curl
  mkdir -p /workspace/wake && cd /workspace/wake && agent call --wake-script > wake.py
  python3 -m venv venv && venv/bin/pip install sherpa-onnx pypinyin
  curl -fL https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01.tar.bz2 | tar xj

运行（声卡编号看 aplay -l 和 arecord -l）：
  venv/bin/python wake.py --word 你好小安 --mic plughw:1,0 --speaker plughw:1,0
唤醒词用四个字、平时不会连着说的话最稳，只能写汉字，可以写多个 --word。多音字的每种读音都认。
听不到就把 --threshold 调小（默认 0.25），误唤醒就调大。-- 后面的参数交给 agent call，例如 -- --idle 20。

长期运行写成 /etc/systemd/system/wake.service，再 systemctl enable --now wake：
  [Service]
  WorkingDirectory=/workspace/wake
  ExecStart=/workspace/wake/venv/bin/python wake.py --word 你好小安 --mic plughw:1,0 --speaker plughw:1,0
  Restart=always
  RestartSec=5
  [Install]
  WantedBy=multi-user.target
重置电脑会清掉 /etc 里的服务文件，在 /workspace/AGENTS.md 里记下怎样装回来。
"""
import argparse
import array
import collections
import glob
import itertools
import os
import subprocess
import sys
import tempfile
import time

import sherpa_onnx
from pypinyin import pinyin
from pypinyin.contrib.tone_convert import to_finals_tone, to_initials

RATE = 24000
CHUNK = RATE // 10 * 2  # 100 毫秒
RAW = ["-f", "S16_LE", "-r", str(RATE), "-c", "1", "-t", "raw"]


def readings(word, known):
    """唤醒词的各种读法，写成模型认识的声母和韵母。同一个字前后读音相同。"""
    each = {c: pinyin(c, heteronym=True)[0] for c in word}
    for way in itertools.islice(itertools.product(*each.values()), 32):
        read = dict(zip(each, way))
        sounds = [f(read[c], strict=False) for c in word for f in (to_initials, to_finals_tone)]
        sounds = [x for x in sounds if x]
        if known.issuperset(sounds):
            yield " ".join(sounds)


def spotter(model, words, threshold):
    """唤醒词按拼音识别，不用训练。"""
    tokens = os.path.join(model, "tokens.txt")
    with open(tokens) as f:
        known = {line.split()[0] for line in f if line.strip()}
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        for word in words:
            ways = list(readings(word, known))
            if not ways:
                sys.exit(f"唤醒词“{word}”不能用，只能写汉字")
            f.writelines(f"{way} @{word}\n" for way in ways)
    part = lambda name: sorted(glob.glob(os.path.join(model, f"{name}-*.onnx")), key=lambda p: "int8" in p)[0]
    return sherpa_onnx.KeywordSpotter(
        tokens=tokens, encoder=part("encoder"), decoder=part("decoder"), joiner=part("joiner"),
        keywords_file=f.name, keywords_threshold=threshold, num_threads=1)


def call(mic, speaker, extra, recent):
    """把麦克风的声音交给 agent call，直到它挂断。同一个 arecord 一直开着，再补上刚录的，紧跟着唤醒词的话不会丢。"""
    phone = subprocess.Popen(["agent", "call", *extra], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    player = subprocess.Popen(["aplay", "-q", "-D", speaker, "-B", "200000", *RAW], stdin=phone.stdout)
    phone.stdout.close()
    while phone.poll() is None:
        sound = recent.popleft() if recent else mic.stdout.read(CHUNK)
        if len(sound) < CHUNK:
            break
        try:
            phone.stdin.write(sound)
            phone.stdin.flush()
        except BrokenPipeError:
            break
    try:
        phone.stdin.close()
    except BrokenPipeError:
        pass
    code = phone.wait()
    player.wait()
    return code


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    p = argparse.ArgumentParser()
    p.add_argument("--word", action="append", required=True)
    p.add_argument("--mic", default="default")
    p.add_argument("--speaker", default="default")
    p.add_argument("--threshold", type=float, default=0.25)
    p.add_argument("--model", default=os.path.join(here, "sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01"))
    p.add_argument("extra", nargs="*")
    a = p.parse_args()
    kws = spotter(a.model, a.word, a.threshold)
    mic = subprocess.Popen(["arecord", "-q", "-D", a.mic, *RAW], stdout=subprocess.PIPE)
    stream = kws.create_stream()
    recent = collections.deque(maxlen=5)
    print("在听唤醒词：" + "、".join(a.word), flush=True)
    while True:
        sound = mic.stdout.read(CHUNK)
        if len(sound) < CHUNK:
            sys.exit("麦克风断开了")
        recent.append(sound)
        stream.accept_waveform(RATE, [s / 32768 for s in array.array("h", sound)])
        while kws.is_ready(stream):
            kws.decode_stream(stream)
        word = kws.get_result(stream)
        if not word:
            continue
        print(time.strftime("%F %T"), "听到", word, flush=True)
        code = call(mic, a.speaker, a.extra, recent)
        print(time.strftime("%F %T"), "挂断" if code == 0 else f"通话没有成功（{code}）", flush=True)
        stream = kws.create_stream()


if __name__ == "__main__":
    main()
