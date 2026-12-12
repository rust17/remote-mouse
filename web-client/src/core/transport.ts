import { ConnectionStatus } from './protocol';

interface TransportOptions {
    onMessage?: (data: unknown) => void;
    onStateChange?: (state: ConnectionStatus, statusText: string) => void;
}

export class Transport {
    private ws: WebSocket | null = null;
    private reconnectTimer: number | null = null;
    private isExplicitlyClosed = false;
    private resumeSocket: WebSocket | null = null;
    private options: TransportOptions;
    private metrics = { packetsSent: 0, bytesSent: 0 };

    constructor(options: TransportOptions) { this.options = options; }

    public getMetrics() {
        const result = { ...this.metrics };
        this.metrics.packetsSent = this.metrics.bytesSent = 0;
        return result;
    }

    public connect(url: string) {
        this.isExplicitlyClosed = false;
        this.resumeSocket = null;
        if (this.reconnectTimer !== null) { clearTimeout(this.reconnectTimer); this.reconnectTimer = null; }
        const prev = this.ws;
        this.ws = null;
        prev?.close();
        this.updateState(ConnectionStatus.Connecting, 'status.connecting');

        try {
            const socket = new WebSocket(url);
            this.ws = socket;
            socket.binaryType = 'arraybuffer';
            socket.onmessage = e => {
                if (this.ws === socket && socket.readyState === WebSocket.OPEN) {
                    this.resumeSocket = null;
                    this.options.onMessage?.(e.data);
                }
            };
            socket.onopen = () => {
                if (this.ws !== socket) return;
                this.updateState(ConnectionStatus.Connected, 'status.connected');
                console.log('WebSocket opened');
            };
            socket.onclose = () => {
                if (this.ws !== socket) return;
                this.ws = null;
                this.updateState(ConnectionStatus.Disconnected, 'status.disconnected');
                if (this.resumeSocket === socket) this.connect(url);
                else this.scheduleReconnect(url);
            };
            socket.onerror = err => {
                if (this.ws !== socket) return;
                console.error('WebSocket error:', err);
                this.updateState(ConnectionStatus.Disconnected, 'status.error');
            };
        } catch (e) {
            console.error('Connection failed synchronously', e);
            this.updateState(ConnectionStatus.Disconnected, 'status.failed');
            this.scheduleReconnect(url);
        }
    }

    public resume(url: string, probe: () => void) {
        if (this.isExplicitlyClosed) return;
        if (this.ws?.readyState === WebSocket.OPEN) { this.resumeSocket = this.ws; probe(); }
        else this.connect(url);
    }

    public disconnect() {
        this.isExplicitlyClosed = true;
        this.resumeSocket = null;
        if (this.reconnectTimer) { clearTimeout(this.reconnectTimer); this.reconnectTimer = null; }
        if (this.ws) {
            const socket = this.ws;
            this.ws = null;
            socket.close();
            this.updateState(ConnectionStatus.Disconnected, 'status.disconnected');
        }
    }

    public send(data: ArrayBuffer | Uint8Array) {
        if (this.ws?.readyState !== WebSocket.OPEN) return false;
        try { this.ws.send(data); } catch { return false; }
        this.metrics.packetsSent++;
        this.metrics.bytesSent += data.byteLength;
        return true;
    }

    private scheduleReconnect(url: string) {
        if (!this.isExplicitlyClosed && this.reconnectTimer === null) {
            this.reconnectTimer = window.setTimeout(() => { this.reconnectTimer = null; this.connect(url); }, 3000);
        }
    }

    private updateState(state: ConnectionStatus, text: string) {
        this.options.onStateChange?.(state, text);
    }
}
