export class ScrollStripHandler {
    private activePointerId: number | null = null;
    private lastY = 0;
    private accumulatorY = 0;
    public sensitivity = 1;
    private element: HTMLElement;
    private callbacks: { onScroll: (sx: number, sy: number) => void };

    constructor(element: HTMLElement, callbacks: { onScroll: (sx: number, sy: number) => void }) {
        this.element = element;
        this.callbacks = callbacks;
        const prevent = (e: Event) => { e.preventDefault(); e.stopPropagation(); };
        for (const t of ['touchstart', 'touchmove', 'touchend', 'touchcancel']) element.addEventListener(t, prevent, { passive: false });
        element.addEventListener('pointerdown', e => this.onDown(e));
        element.addEventListener('pointermove', e => this.onMove(e));
        for (const t of ['pointerup', 'pointercancel', 'lostpointercapture'] as const) {
            element.addEventListener(t, e => { if (this.activePointerId === e.pointerId) this.resetState(); });
        }
        document.addEventListener('visibilitychange', () => { if (document.hidden) this.resetState(); });
        window.addEventListener('pagehide', () => this.resetState());
    }

    public setSensitivity(val: number) { this.sensitivity = val; }

    private onDown(e: PointerEvent) {
        e.stopPropagation(); e.preventDefault();
        if (this.activePointerId !== null) return;
        this.activePointerId = e.pointerId;
        this.lastY = e.clientY;
        this.accumulatorY = 0;
        this.element.classList.add('active');
        try { this.element.setPointerCapture(e.pointerId); } catch { /* ignore */ }
    }

    private onMove(e: PointerEvent) {
        if (this.activePointerId !== e.pointerId) return;
        this.accumulatorY += (e.clientY - this.lastY) * this.sensitivity;
        this.lastY = e.clientY;
        const stepY = Math.trunc(this.accumulatorY);
        if (stepY) { this.accumulatorY -= stepY; this.callbacks.onScroll(0, stepY); }
    }

    public resetState() {
        const id = this.activePointerId;
        this.activePointerId = null;
        this.accumulatorY = 0;
        this.element.classList.remove('active');
        if (id !== null) { try { this.element.releasePointerCapture(id); } catch { /* ignore */ } }
    }
}
