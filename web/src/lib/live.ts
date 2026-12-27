import { getCsrfToken } from '@/api/client'

const RATE = 24000
const MAX_LAG = 0.6
/** 助手的话最多排队这么久。上游可能发得比播放快，不能当成积压丢掉。 */
const MAX_QUEUE = 120
export class Phone {
  private audio = new AudioContext({ sampleRate: RATE })
  private mic?: MediaStream
  private ws?: WebSocket
  private input?: AudioWorkletNode
  private playing = new Set<AudioBufferSourceNode>()
  private until = 0
  private ready = false
  private ended = false
  private speaking = false
  private muted = false

  constructor(private report: (type: string, text?: string, role?: string) => void) {}

  async start(entry: string, id: string) {
    await this.audio.resume()
    await this.audio.audioWorklet.addModule('/microphone.js')
    if (this.ended) return
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true },
    })
    if (this.ended) {
      stream.getTracks().forEach(t => t.stop())
      return
    }
    this.mic = stream
    stream.getAudioTracks()[0]!.onended = () => this.fail('麦克风连接已断开，请重新拨打。')
    this.input = new AudioWorkletNode(this.audio, 'microphone', { numberOfOutputs: 0 })
    this.audio.createMediaStreamSource(stream).connect(this.input)
    this.input.port.onmessage = (e) => this.capture(e.data)
    const ws = this.ws = new WebSocket('/api/live')
    ws.binaryType = 'arraybuffer'
    ws.onopen = () => this.send({ type: 'start', entry, instance_id: id, csrf: getCsrfToken() })
    ws.onmessage = ({ data }) => {
      if (this.ended) return
      if (data instanceof ArrayBuffer) return this.play(data)
      const msg = JSON.parse(data)
      if (msg.type === 'ready') {
        this.ready = true
        this.report('ready')
      } else if (msg.type === 'caption') this.report('caption', msg.delta, msg.role)
      else if (msg.type === 'error') this.fail(msg.message)
    }
    ws.onclose = () => this.fail('连接已断开，请重新拨打。')
  }

  private send(message: object) {
    if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(message))
  }

  private fail(message: string) {
    if (!this.ended) {
      this.stop()
      this.report('error', message)
    }
  }

  private capture(data: ArrayBuffer) {
    if (!this.ready || this.ended || this.muted || this.ws?.readyState !== WebSocket.OPEN) return
    if (this.ws.bufferedAmount > RATE * 2 * MAX_LAG) {
      this.fail('网络持续拥塞，请重新拨打。')
      return
    }
    this.ws.send(data)
    let energy = 0
    for (const x of new Int16Array(data)) energy += (x / 32768) ** 2
    const voice = energy / 480 > 0.001
    if (voice && this.speaking) this.flush()
    this.speaking = voice
  }

  private flush() {
    for (const source of this.playing) source.stop()
    this.playing.clear()
    this.until = 0
  }

  private play(data: ArrayBuffer) {
    if (!data.byteLength || data.byteLength % 2) return
    const view = new DataView(data)
    const buffer = this.audio.createBuffer(1, data.byteLength / 2, RATE)
    const out = buffer.getChannelData(0)
    let silent = true
    for (let i = 0; i < out.length; i++) {
      out[i] = view.getInt16(i * 2, true) / 32768
      if (Math.abs(out[i]!) > 0.005) silent = false
    }
    // 网络停顿后靠跳过静音赶上进度，说话的部分一句不丢。
    const queued = this.until - this.audio.currentTime
    if (silent && queued > MAX_LAG) return
    if (queued > MAX_QUEUE) this.flush()
    const source = this.audio.createBufferSource()
    source.buffer = buffer
    source.connect(this.audio.destination)
    this.playing.add(source)
    source.onended = () => this.playing.delete(source)
    this.until = Math.max(this.audio.currentTime, this.until)
    source.start(this.until)
    this.until += buffer.duration
  }

  mute(value: boolean) {
    this.muted = value
    this.speaking = false
    this.mic?.getAudioTracks().forEach(t => { t.enabled = !value })
    this.send({ type: value ? 'mute' : 'unmute' })
  }

  stop() {
    if (this.ended) return
    this.ended = true
    this.send({ type: 'hangup' })
    this.ws?.close()
    this.input?.port.close()
    this.mic?.getTracks().forEach(t => t.stop())
    this.flush()
    void this.audio.close()
  }
}
