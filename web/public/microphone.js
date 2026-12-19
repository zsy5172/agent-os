// AudioContext 已将设备采样率转为 24 kHz。每 20 ms 交付一帧单声道 PCM。
class Microphone extends AudioWorkletProcessor {
  frame = new DataView(new ArrayBuffer(960))
  index = 0
  process(inputs) {
    const samples = inputs[0]?.[0]
    if (samples) for (const x of samples) {
      this.frame.setInt16(this.index, Math.round(Math.max(-1, Math.min(1, x)) * (x < 0 ? 32768 : 32767)), true)
      this.index += 2
      if (this.index === 960) {
        this.port.postMessage(this.frame.buffer, [this.frame.buffer])
        this.frame = new DataView(new ArrayBuffer(960))
        this.index = 0
      }
    }
    return true
  }
}
registerProcessor('microphone', Microphone)
