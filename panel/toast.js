import { h, icon, detailsList, verificationLink } from './dom.js';

const TTL_MS = { success: 6000, info: 6000, warning: 9000, error: 10000 };

export function createToasts(container) {
  function show(kind, message, err = null) {
    const box = h('div', {
      class: `toast toast-${kind}`,
      role: kind === 'error' ? 'alert' : 'status',
    });
    box.append(h('div', { class: 'toast-msg' }, message));
    const verification = verificationLink(err);
    if (verification) {
      box.append(
        h('div', { class: 'verification-cta' },
          h('a', {
            href: verification.url,
            target: '_blank', rel: 'noopener noreferrer',
          }, 'Open the verification page'),
        ),
      );
    }
    if (err && err.details && err.details.length) {
      box.append(detailsList(err.details));
    }
    const close = h('button', {
      class: 'icon-btn toast-close',
      type: 'button',
      'aria-label': 'Dismiss notification',
    }, icon('x'));
    close.addEventListener('click', () => dismiss());
    box.append(close);
    container.append(box);
    while (container.children.length > 6) container.firstElementChild.remove();
    container.scrollTop = container.scrollHeight;

    const timer = setTimeout(dismiss, TTL_MS[kind] ?? 6000);
    function dismiss() {
      clearTimeout(timer);
      box.classList.add('toast-out');
      setTimeout(() => box.remove(), 160);
    }
  }

  return {
    success: (m, e) => show('success', m, e),
    error: (m, e) => show('error', m, e),
    warning: (m, e) => show('warning', m, e),
    info: (m, e) => show('info', m, e),
  };
}
