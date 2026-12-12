export type ControlMode = 'computer' | 'tv';

const DOUBLE_TAP_INTERVAL = 300;
const DOUBLE_TAP_DISTANCE = 24;
const TAP_MOVEMENT_THRESHOLD = 4;

interface TouchpadCallbacks {
    onMove: (dx: number, dy: number) => void;
    onClick: (button: number) => void;
    onScroll: (sx: number, sy: number) => void;
    onDrag: (active: boolean) => void;
}

export class TouchpadHandler {
    private pointers = new Map<number, { x: number; y: number; startX: number; startY: number }>();
    private dragPointerCount = 0;
    private pendingTap: { x: number; y: number; time: number } | null = null;
    private pendingTapTimer: number | null = null;
    private tapStartedAt = 0;
    private doubleTapCandidate = false;
    private hasMoved = false;
    private maxPointers = 0;
    private cancelled = false;
    private mode: ControlMode = 'computer';
    private accX = 0;
    private accY = 0;
    private scrollAccX = 0;
    private scrollAccY = 0;
    public sensitivity = 2;
    public scrollSensitivity = 1;
    private element: HTMLElement;
    private callbacks: TouchpadCallbacks;

    constructor(element: HTMLElement, callbacks: TouchpadCallbacks) {
        this.element = element;
        this.callbacks = callbacks;
        const prevent = (e: Event) => { e.preventDefault(); e.stopPropagation(); };
        for (const t of ['touchstart', 'touchmove', 'touchend', 'touchcancel', 'contextmenu', 'gesturestart', 'gesturechange', 'gestureend']) {
            element.addEventListener(t, prevent, { passive: false });
        }
        element.addEventListener('pointerdown', e => this.handlePointerDown(e));
        element.addEventListener('pointermove', e => this.handlePointerMove(e));
        for (const t of ['pointerup', 'pointercancel', 'lostpointercapture'] as const) {
            element.addEventListener(t, e => this.handlePointerUp(e));
        }
        document.addEventListener('visibilitychange', () => { if (document.hidden) this.resetState(); });
        window.addEventListener('pagehide', () => this.resetState());
    }

    public setSensitivity(val: number) { this.sensitivity = val; }
    public setScrollSensitivity(val: number) { this.scrollSensitivity = val; }
    public setMode(mode: ControlMode) { if (mode !== this.mode) { this.resetState(); this.mode = mode; } }

    public resetState() {
        if (this.dragPointerCount) this.callbacks.onDrag(false);
        this.dragPointerCount = 0;
        this.clearPendingTap();
        this.doubleTapCandidate = false;
        const ids = [...this.pointers.keys()];
        this.pointers.clear();
        for (const id of ids) { try { this.element.releasePointerCapture(id); } catch { /* ignore */ } }
        this.hasMoved = this.cancelled = false;
        this.maxPointers = 0;
        this.clearAccumulators();
    }

    private clearAccumulators() { this.accX = this.accY = this.scrollAccX = this.scrollAccY = 0; }
    private pausePendingTap() { if (this.pendingTapTimer !== null) window.clearTimeout(this.pendingTapTimer); this.pendingTapTimer = null; }
    private clearPendingTap() { this.pausePendingTap(); this.pendingTap = null; }
    private flushPendingTap() { if (this.pendingTap) { this.clearPendingTap(); this.callbacks.onClick(1); } }

    private handlePointerDown(e: PointerEvent) {
        e.preventDefault();
        if (this.pointers.size === 0) {
            this.hasMoved = this.cancelled = false;
            this.maxPointers = 0;
            this.tapStartedAt = Date.now();
            this.doubleTapCandidate = this.pendingTap !== null
                && this.tapStartedAt - this.pendingTap.time <= DOUBLE_TAP_INTERVAL
                && Math.hypot(e.clientX - this.pendingTap.x, e.clientY - this.pendingTap.y) <= DOUBLE_TAP_DISTANCE;
            if (this.doubleTapCandidate) this.pausePendingTap();
            else this.flushPendingTap();
        } else {
            this.flushPendingTap();
            this.doubleTapCandidate = false;
            if (this.dragPointerCount === 1) {
                this.dragPointerCount = 0;
                this.callbacks.onDrag(false);
                this.cancelled = true;
            }
        }
        this.pointers.set(e.pointerId, { x: e.clientX, y: e.clientY, startX: e.clientX, startY: e.clientY });
        this.maxPointers = Math.max(this.maxPointers, this.pointers.size);
        this.clearAccumulators();
        try { this.element.setPointerCapture(e.pointerId); } catch { /* ignore */ }
        if (this.pointers.size === 3 && !this.cancelled) {
            this.dragPointerCount = 3;
            this.callbacks.onDrag(true);
        }
    }

    private handlePointerMove(e: PointerEvent) {
        const prev = this.pointers.get(e.pointerId);
        if (!prev || this.cancelled) return;
        let rawDx = e.clientX - prev.x, rawDy = e.clientY - prev.y;
        prev.x = e.clientX; prev.y = e.clientY;
        const dist = Math.hypot(e.clientX - prev.startX, e.clientY - prev.startY);
        if (this.pointers.size === 1 && this.maxPointers === 1 && !this.hasMoved) {
            if (dist <= TAP_MOVEMENT_THRESHOLD) return;
            rawDx = e.clientX - prev.startX; rawDy = e.clientY - prev.startY;
            if (this.doubleTapCandidate) {
                this.doubleTapCandidate = false;
                this.clearPendingTap();
                this.dragPointerCount = 1;
                this.callbacks.onDrag(true);
            }
        }
        if (dist > 2) this.hasMoved = true;
        if ((this.pointers.size === 1 && this.maxPointers === 1) || this.dragPointerCount) {
            this.accX += rawDx * this.sensitivity; this.accY += rawDy * this.sensitivity;
            const dx = Math.trunc(this.accX), dy = Math.trunc(this.accY);
            if (dx || dy) { this.accX -= dx; this.accY -= dy; this.callbacks.onMove(dx, dy); this.hasMoved = true; }
        } else if (this.pointers.size === 2 && this.maxPointers === 2 && e.pointerId === this.pointers.keys().next().value) {
            this.scrollAccX += rawDx * this.scrollSensitivity; this.scrollAccY += rawDy * this.scrollSensitivity;
            const sx = Math.trunc(this.scrollAccX), sy = Math.trunc(this.scrollAccY);
            if (sx || sy) { this.scrollAccX -= sx; this.scrollAccY -= sy; this.callbacks.onScroll(sx, sy); this.hasMoved = true; }
        }
    }

    private handlePointerUp(e: PointerEvent) {
        if (!this.pointers.has(e.pointerId)) return;
        if (e.type !== 'pointerup') { this.cancelled = true; this.clearPendingTap(); }
        this.pointers.delete(e.pointerId);
        const wasDouble = this.doubleTapCandidate;
        this.doubleTapCandidate = false;
        if (this.dragPointerCount && this.pointers.size < this.dragPointerCount) {
            this.dragPointerCount = 0;
            this.callbacks.onDrag(false);
        }
        try { this.element.releasePointerCapture(e.pointerId); } catch { /* ignore */ }
        if (this.pointers.size === 0 && !this.cancelled && !this.hasMoved) {
            if (this.maxPointers === 1) {
                if (wasDouble) { this.flushPendingTap(); this.callbacks.onClick(1); }
                else if (Date.now() - this.tapStartedAt <= DOUBLE_TAP_INTERVAL) {
                    this.pendingTap = { x: e.clientX, y: e.clientY, time: Date.now() };
                    this.pendingTapTimer = window.setTimeout(() => this.flushPendingTap(), DOUBLE_TAP_INTERVAL);
                } else this.callbacks.onClick(1);
            } else if (this.maxPointers === 2) this.callbacks.onClick(2);
        }
    }
}
