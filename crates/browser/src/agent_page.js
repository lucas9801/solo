// SOLO: what agents' browser tools run inside a page. Defines window.__soloAgent
// once per document and returns it; the tools call its methods through
// Runtime.evaluate. Elements the agent can act on get a short reference (e1, e2,
// ...) that is only valid for the document it was read from.
(() => {
  if (window.__soloAgent) {
    return window.__soloAgent;
  }
  const refs = new Map();
  let nextRef = 1;

  const collapse = (text) => (text || '').replace(/\s+/g, ' ').trim();
  const clip = (text, limit) => {
    text = collapse(text);
    return text.length > limit ? text.slice(0, limit - 1) + '…' : text;
  };
  const isVisible = (el) => {
    if (el.hidden || el.getAttribute('aria-hidden') === 'true') return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') return false;
    return true;
  };
  const hasBox = (el) => {
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  };

  const INPUT_ROLES = {
    button: 'button', submit: 'button', reset: 'button', image: 'button',
    checkbox: 'checkbox', radio: 'radio', range: 'slider', file: 'file input',
    color: 'color input', hidden: null,
  };
  const TAG_ROLES = {
    a: 'link', button: 'button', select: 'combobox', textarea: 'textbox', summary: 'button',
  };
  const ARIA_ROLES = new Set([
    'button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'checkbox', 'radio',
    'switch', 'option', 'combobox', 'textbox', 'searchbox', 'slider', 'spinbutton', 'treeitem',
  ]);

  const roleOf = (el) => {
    const tag = el.tagName.toLowerCase();
    const aria = el.getAttribute('role');
    if (aria && ARIA_ROLES.has(aria)) return aria;
    if (tag === 'input') {
      const type = (el.getAttribute('type') || 'text').toLowerCase();
      if (type in INPUT_ROLES) return INPUT_ROLES[type];
      return 'textbox';
    }
    if (tag === 'a') return el.hasAttribute('href') ? 'link' : null;
    if (TAG_ROLES[tag]) return TAG_ROLES[tag];
    if (el.isContentEditable && el.parentElement && !el.parentElement.isContentEditable) return 'textbox';
    return null;
  };

  const nameOf = (el) => {
    const label = el.getAttribute('aria-label');
    if (label) return clip(label, 80);
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby) {
      const text = labelledby.split(/\s+/).map((id) => {
        const target = document.getElementById(id);
        return target ? target.textContent : '';
      }).join(' ');
      if (collapse(text)) return clip(text, 80);
    }
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' || tag === 'textarea' || tag === 'select') {
      if (el.labels && el.labels.length) {
        const text = Array.from(el.labels).map((l) => l.textContent).join(' ');
        if (collapse(text)) return clip(text, 80);
      }
      const type = (el.getAttribute('type') || '').toLowerCase();
      if (['button', 'submit', 'reset'].includes(type) && el.value) return clip(el.value, 80);
      if (el.placeholder) return clip(el.placeholder, 80);
      if (el.name) return clip(el.name, 80);
      return '';
    }
    const text = collapse(el.textContent);
    if (text) return clip(text, 80);
    const img = el.querySelector && el.querySelector('img[alt]');
    if (img && img.alt) return clip(img.alt, 80);
    if (el.title) return clip(el.title, 80);
    return '';
  };

  const looksClickable = (el) => {
    if (el.hasAttribute('onclick') || el.hasAttribute('data-onclick')) return true;
    const style = getComputedStyle(el);
    if (style.cursor !== 'pointer') return false;
    const parent = el.parentElement;
    if (parent && getComputedStyle(parent).cursor === 'pointer') return false;
    return collapse(el.textContent).length > 0 || !!el.querySelector('img,svg');
  };

  const extras = (el, role) => {
    const parts = [];
    const tag = el.tagName.toLowerCase();
    if (role === 'link' && el.getAttribute('href')) parts.push('href=' + clip(el.href || el.getAttribute('href'), 120));
    if (tag === 'input' || tag === 'textarea') {
      const type = (el.getAttribute('type') || 'text').toLowerCase();
      if (type === 'checkbox' || type === 'radio') {
        parts.push(el.checked ? 'checked' : 'unchecked');
      } else if (type === 'password') {
        if (el.value) parts.push('value=••••');
      } else if (!['button', 'submit', 'reset', 'file', 'image'].includes(type) && el.value) {
        parts.push('value=' + JSON.stringify(clip(el.value, 120)));
      }
    }
    if (tag === 'select') {
      const chosen = el.options[el.selectedIndex];
      if (chosen) parts.push('selected=' + JSON.stringify(clip(chosen.textContent, 60)));
    }
    if (el.getAttribute('aria-checked')) parts.push('checked=' + el.getAttribute('aria-checked'));
    if (el.getAttribute('aria-selected') === 'true') parts.push('selected');
    if (el.getAttribute('aria-expanded')) parts.push('expanded=' + el.getAttribute('aria-expanded'));
    if (el.disabled || el.getAttribute('aria-disabled') === 'true') parts.push('disabled');
    return parts;
  };

  const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'svg', 'canvas']);

  const snapshot = (options) => {
    const limit = Math.max(500, Math.min(options && options.maxChars || 12000, 200000));
    refs.clear();
    nextRef = 1;
    const lines = [];
    let size = 0;
    let truncated = false;
    let pending = '';
    const push = (line) => {
      if (truncated) return;
      if (size + line.length > limit) {
        truncated = true;
        return;
      }
      lines.push(line);
      size += line.length + 1;
    };
    const flush = () => {
      if (pending) {
        push(clip(pending, 400));
        pending = '';
      }
    };

    const visit = (node, clickableAncestor) => {
      if (truncated) return;
      if (node.nodeType === Node.TEXT_NODE) {
        const text = collapse(node.nodeValue);
        if (text) pending += (pending ? ' ' : '') + text;
        return;
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return;
      const tag = node.tagName.toLowerCase();
      if (SKIP.has(tag) || !isVisible(node)) return;

      if (tag === 'iframe' || tag === 'frame') {
        flush();
        push('- iframe ' + JSON.stringify(clip(node.getAttribute('src') || '', 100)) + ' (its content is not shown)');
        return;
      }
      if (/^h[1-6]$/.test(tag)) {
        flush();
        const text = clip(node.textContent, 200);
        if (text) push('#'.repeat(Number(tag[1])) + ' ' + text);
        return;
      }
      if (tag === 'img') {
        const alt = node.getAttribute('alt');
        if (alt) { flush(); push('- img ' + JSON.stringify(clip(alt, 100))); }
        return;
      }

      let role = roleOf(node);
      if (role === null && !clickableAncestor && tag !== 'body' && tag !== 'html' && looksClickable(node)) {
        role = 'clickable';
      }
      if (role && hasBox(node)) {
        flush();
        const ref = 'e' + nextRef++;
        refs.set(ref, node);
        const name = nameOf(node);
        const parts = extras(node, role);
        push('- ' + role + (name ? ' ' + JSON.stringify(name) : '') + ' [ref=' + ref + ']' + (parts.length ? ' ' + parts.join(' ') : ''));
        // The name already holds the text of what's inside.
        return;
      }

      const block = getComputedStyle(node).display !== 'inline';
      if (block) flush();
      if (node.shadowRoot) {
        for (const child of node.shadowRoot.childNodes) visit(child, clickableAncestor);
      }
      for (const child of node.childNodes) visit(child, clickableAncestor);
      if (block) flush();
    };

    visit(document.body || document.documentElement, false);
    flush();
    const header = [
      'Page: ' + clip(document.title, 150) + ' (' + location.href + ')',
      'Scroll: ' + Math.round(window.scrollY) + ' of ' + Math.max(0, Math.round(document.documentElement.scrollHeight - window.innerHeight)) + ' px; viewport ' + window.innerWidth + 'x' + window.innerHeight,
    ];
    return header.concat(lines).join('\n') + (truncated ? '\n… (cut off at ' + limit + ' characters; pass a bigger max_chars to read more)' : '');
  };

  const find = (ref) => {
    const el = refs.get(ref);
    if (!el) return { error: 'No element ' + ref + ' on this page now: read the page again (references change when the page does).' };
    if (!el.isConnected) return { error: 'Element ' + ref + ' is gone from the page: read the page again.' };
    return { el };
  };

  window.__soloAgent = {
    snapshot,
    text: () => (document.body ? document.body.innerText : ''),
    locate: (ref) => {
      const found = find(ref);
      if (found.error) return found;
      const el = found.el;
      el.scrollIntoView({ block: 'center', inline: 'center' });
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return { error: 'Element ' + ref + ' has no size on the page (hidden?).' };
      return {
        x: rect.left + rect.width / 2,
        y: rect.top + rect.height / 2,
        tag: el.tagName.toLowerCase(),
        disabled: !!el.disabled || el.getAttribute('aria-disabled') === 'true',
      };
    },
    prepareText: (ref, clear) => {
      const found = find(ref);
      if (found.error) return found;
      const el = found.el;
      const tag = el.tagName.toLowerCase();
      if (el.disabled || el.readOnly) return { error: 'Element ' + ref + ' is disabled or read-only.' };
      if (tag === 'select') return { kind: 'select' };
      el.scrollIntoView({ block: 'center', inline: 'center' });
      el.focus();
      const type = (el.getAttribute('type') || 'text').toLowerCase();
      if (tag === 'input' && (type === 'checkbox' || type === 'radio' || type === 'button' || type === 'submit' || type === 'file')) {
        return { error: 'Element ' + ref + ' is not a text field: click it instead.' };
      }
      if (tag === 'input' || tag === 'textarea') {
        if (clear) el.select(); else el.setSelectionRange(el.value.length, el.value.length);
        return { kind: 'text' };
      }
      if (el.isContentEditable) {
        const range = document.createRange();
        range.selectNodeContents(el);
        if (!clear) range.collapse(false);
        const selection = getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        return { kind: 'text' };
      }
      return { error: 'Element ' + ref + ' does not take text.' };
    },
    choose: (ref, wanted) => {
      const found = find(ref);
      if (found.error) return found;
      const el = found.el;
      const options = Array.from(el.options);
      const match = options.find((o) => o.value === wanted) || options.find((o) => collapse(o.textContent) === collapse(wanted))
        || options.find((o) => collapse(o.textContent).toLowerCase().includes(collapse(wanted).toLowerCase()));
      if (!match) {
        return { error: 'No option "' + wanted + '". Options: ' + options.map((o) => JSON.stringify(collapse(o.textContent))).join(', ') };
      }
      el.value = match.value;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
      return { chosen: collapse(match.textContent) };
    },
    focus: (ref) => {
      const found = find(ref);
      if (found.error) return found;
      found.el.focus();
      return { ok: true };
    },
  };
  return window.__soloAgent;
})()
