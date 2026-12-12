export function installNativeHapticTargets(root: HTMLElement) {
    const isIOS = /iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
    if (!isIOS || typeof navigator.vibrate === 'function' || !('switch' in document.createElement('input'))) return;

    root.querySelectorAll<HTMLButtonElement>('button').forEach(btn => {
        if (btn.disabled || btn.closest('.native-haptic-target')) return;
        const wrapper = document.createElement('span');
        wrapper.className = 'native-haptic-target';
        wrapper.style.setProperty('--haptic-radius', getComputedStyle(btn).borderRadius);
        btn.before(wrapper);
        wrapper.append(btn);

        const input = document.createElement('input');
        input.type = 'checkbox';
        input.setAttribute('switch', '');
        input.className = 'native-haptic-switch';
        input.tabIndex = -1;
        input.setAttribute('aria-hidden', 'true');
        input.addEventListener('click', e => { e.stopPropagation(); if (!btn.disabled) btn.click(); });
        wrapper.append(input);
    });

    root.querySelectorAll<HTMLInputElement>('.switch > input[type="checkbox"]').forEach(input => {
        input.setAttribute('switch', '');
        input.classList.add('native-haptic-switch');
    });
}
