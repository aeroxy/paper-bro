// paper-bro lab kit. Runs inside each lab's sandboxed iframe (opaque origin),
// before the lab's own code. It gives labs a few tested drawing helpers, turns
// silent failures (NaN data, zero-size canvases) into thrown errors, and talks
// to the course page only through postMessage: height, ready/failed, errors,
// and the self-test the QA browser asks for.
(function () {
  var post = function (m) { m.pb = 1; parent.postMessage(m, '*'); };
  var errors = [];
  var report = function (msg) {
    msg = String(msg).slice(0, 400);
    if (errors.length < 20) errors.push(msg);
    post({ type: 'error', message: msg });
  };
  addEventListener('error', function (e) { report(e.message || 'error'); });
  addEventListener('unhandledrejection', function (e) {
    var r = e.reason; report('Unhandled promise rejection: ' + (r && r.message ? r.message : r));
  });

  // On a phone, a finger dragged across a canvas scrolls the page, and the
  // browser cancels the pointer the lab was following, so a lab that drags
  // on a canvas never gets the drag; labs rarely set touch-action themselves.
  // A canvas that listens for both a press and a move, pointer or touch, is
  // one the reader drags on: it keeps its touches, unless the lab chose a
  // touch-action of its own. A canvas that is only tapped or hovered still
  // lets the page scroll. One that isn't on the page yet is decided once it
  // is, so that a touch-action the lab's stylesheet gives it there is kept.
  var presses = new WeakSet(), moves = new WeakSet(), waiting = [], watcher = null;
  var listen = EventTarget.prototype.addEventListener;
  var hold = function (cv) {
    if (!cv.style.touchAction && getComputedStyle(cv).touchAction === 'auto') cv.style.touchAction = 'none';
  };
  var later = function (cv) {
    if (waiting.indexOf(cv) < 0) waiting.push(cv);
    if (watcher) return;
    watcher = new MutationObserver(function () {
      waiting = waiting.filter(function (c) { if (!c.isConnected) return true; hold(c); return false; });
      if (!waiting.length) { watcher.disconnect(); watcher = null; }
    });
    watcher.observe(document, { childList: true, subtree: true });
  };
  EventTarget.prototype.addEventListener = function (type, fn, opts) {
    if (this instanceof HTMLCanvasElement) {
      if (type === 'pointerdown' || type === 'touchstart') presses.add(this);
      if (type === 'pointermove' || type === 'touchmove') moves.add(this);
      if (presses.has(this) && moves.has(this)) { if (this.isConnected) hold(this); else later(this); }
    }
    return listen.call(this, type, fn, opts);
  };

  window.$ = function (s, r) { return (r || document).querySelector(s); };
  window.$$ = function (s, r) { return Array.prototype.slice.call((r || document).querySelectorAll(s)); };
  window.REDUCED = matchMedia('(prefers-reduced-motion: reduce)').matches;

  window.hiDPI = function (cv, w, h) {
    if (!cv || !cv.getContext) throw new Error('hiDPI: not a canvas');
    w = w || cv.clientWidth; h = h || cv.clientHeight;
    if (!(w > 0 && h > 0)) throw new Error('hiDPI: the canvas has zero size');
    var d = window.devicePixelRatio || 1;
    cv.width = Math.round(w * d); cv.height = Math.round(h * d);
    // clientHeight leaves out the border, but under box-sizing: border-box
    // the style height includes it. Add it back, or every redraw (a lab
    // animating, a plot following a slider) shrinks the canvas until it's gone.
    var cs = getComputedStyle(cv);
    var border = cs.boxSizing === 'border-box' ? parseFloat(cs.borderTopWidth) + parseFloat(cs.borderBottomWidth) : 0;
    cv.style.height = (h + border) + 'px';
    var c = cv.getContext('2d'); c.setTransform(d, 0, 0, d, 0, 0); return c;
  };

  // A lab is laid out in a frame about 700 px wide, and on a phone the frame
  // is 260 to 340. Canvas text placed for the wide frame runs past the
  // canvas's edge there and is cut. Text that would keep at least half its
  // width is drawn narrower instead, fitted between its anchor and the edge
  // (fillText's maxWidth), so all of it shows; a smaller maxWidth of the
  // lab's own still holds. Turned or mirrored text, and text that would
  // lose more than half its width, is drawn as the lab asked.
  var CTX = CanvasRenderingContext2D.prototype;
  ['fillText', 'strokeText'].forEach(function (name) {
    var draw = CTX[name];
    CTX[name] = function (text, x, y, maxWidth) {
      var c = this.canvas, m = arguments.length >= 3 && c && c.width ? this.getTransform() : null;
      var cap = arguments.length > 3 && maxWidth !== undefined ? +maxWidth : Infinity;
      if (!m || m.b || m.c || !(m.a > 0) || !(cap > 0)) return draw.apply(this, arguments);
      var left = -m.e / m.a, right = (c.width - m.e) / m.a, a = this.textAlign, rtl = this.direction === 'rtl';
      if (a === 'start') a = rtl ? 'right' : 'left';
      else if (a === 'end') a = rtl ? 'left' : 'right';
      var room = (a === 'center' ? 2 * Math.min(x - left, right - x) : a === 'right' ? x - left : right - x) - 2;
      var w = Math.min(this.measureText(String(text)).width, cap);
      if (!(w > room && room >= w / 2)) return draw.apply(this, arguments);
      return draw.call(this, text, x, y, room);
    };
  });

  var finite = function (v, what) {
    if (typeof v !== 'number' || !isFinite(v)) throw new Error(what + ' is not a finite number (' + v + ')');
    return v;
  };
  var niceTicks = function (lo, hi, n) {
    var span = hi - lo || 1, step = Math.pow(10, Math.floor(Math.log10(span / n)));
    [1, 2, 2.5, 5, 10].some(function (m) { if (span / (step * m) <= n) { step *= m; return true; } return false; });
    var out = [], t = Math.ceil(lo / step) * step;
    for (; t <= hi + step * 1e-9; t += step) out.push(+t.toFixed(10));
    return out;
  };
  var label = function (v) {
    var a = Math.abs(v);
    return a !== 0 && (a >= 1e4 || a < 1e-2) ? v.toExponential(1) : String(+v.toFixed(3));
  };
  // A canvas is silent to a screen reader. One the kit drew on gets a name
  // saying what it shows, unless the lab named it itself.
  var describe = function (cv, text) {
    if (cv.hasAttribute('aria-label') && !cv.hasAttribute('data-pb-named')) return;
    cv.setAttribute('role', 'img');
    cv.setAttribute('aria-label', text);
    cv.setAttribute('data-pb-named', '');
  };
  var list = function (xs) { return xs.filter(function (x) { return x !== '' && x != null; }).join(', '); };
  // Text width in a font, measured on a context of the kit's own, so nothing
  // a lab left on its canvas's context (letter spacing, say) skews it.
  var ruler = null;
  var measure = function (font, text) {
    ruler = ruler || document.createElement('canvas').getContext('2d');
    ruler.font = font;
    return ruler.measureText(text).width;
  };
  // Text cut to fit `max` pixels in `font`, ending in an ellipsis. It cuts
  // between graphemes (what a reader sees as one character, an emoji with
  // its modifiers included), and finds the cut by halving, so a long label
  // costs a few measurements, not one per character. Where not even one
  // character and the ellipsis fit, nothing is drawn rather than run off the
  // canvas. A browser without Intl.Segmenter leaves the text whole rather
  // than risk splitting a character.
  var segmenter = null;
  var fit = function (font, text, max) {
    text = text.trim();
    var whole = measure(font, text);
    if (whole <= max || !(window.Intl && Intl.Segmenter)) return text;
    segmenter = segmenter || new Intl.Segmenter(undefined, { granularity: 'grapheme' });
    var gs = Array.from(segmenter.segment(text), function (g) { return g.segment; }), lo = 1, hi = gs.length - 1;
    var cut = function (n) { return gs.slice(0, n).join('').replace(/\s+$/, '') + '…'; };
    while (lo < hi) {
      var mid = Math.ceil((lo + hi) / 2);
      if (measure(font, cut(mid)) <= max) lo = mid; else hi = mid - 1;
    }
    var out = gs.length > 1 ? cut(lo) : '';
    return out && measure(font, out) <= max ? out : '';
  };

  // Canvases PB.plot made taller for a wrapped legend: the height each had
  // before, and the style height it was given.
  var grown = new WeakMap();

  var PB = {
    color: {
      ink: '#0B0B0B', action: '#D85A30', status: '#2E6BE6', muted: '#A1A1AA', grid: '#E4E4E7',
      soft: '#FDF3EF', danger: '#DC2626', warning: '#D97706',
      series: ['#D85A30', '#2E6BE6', '#0B0B0B', '#D97706', '#7C3AED', '#059669']
    },

    fmt: function (v, d) { d = d == null ? 2 : d; return (v < 0 ? '−' : '') + Math.abs(v).toFixed(d); },

    // Wire every range, checkbox and select in the lab: on any change, read
    // them all into {name: value} (by name, else id), copy values into
    // elements marked data-show="name" (data-digits="n" to round), and call
    // update(values). Calls update once straight away.
    bindSliders: function (update, root) {
      root = root || document;
      var inputs = $$('input[type=range],input[type=checkbox],select', root);
      var run = function () {
        var v = {};
        inputs.forEach(function (i) {
          var k = i.name || i.id; if (!k) return;
          v[k] = i.type === 'checkbox' ? i.checked : i.tagName === 'SELECT' ? i.value : parseFloat(i.value);
        });
        $$('[data-show]', root).forEach(function (el) {
          var k = el.getAttribute('data-show'); if (!(k in v)) return;
          var x = v[k], d = el.getAttribute('data-digits');
          el.textContent = typeof x === 'number' ? (d != null ? PB.fmt(x, +d) : String(x)) : String(x);
        });
        update(v);
      };
      inputs.forEach(function (i) { i.addEventListener('input', run); i.addEventListener('change', run); });
      run();
      return run;
    },

    // Line, scatter, bar and area series on shared axes.
    //   PB.plot(canvas, {series: [{points: [[x, y], ...], kind: 'line', label, color}],
    //                    x: {min, max, label}, y: {min, max, label}, height: 260})
    // Returns {x(v), y(v), ctx} so a lab can draw extra marks on top.
    plot: function (cv, o) {
      o = o || {}; var series = o.series || [];
      if (!series.length) throw new Error('PB.plot: no series');
      if (!cv || !cv.getContext) throw new Error('PB.plot: not a canvas');
      var W = cv.clientWidth || 600, H = o.height || cv.clientHeight || 260, grew = grown.get(cv);
      // A canvas grown for an earlier legend goes back to its own height,
      // unless the lab has resized it since.
      if (!o.height && grew && cv.style.height === grew.style) H = grew.from;
      var xs = [], ys = [];
      series.forEach(function (s, si) {
        if (!s.points || !s.points.length) throw new Error('PB.plot: series ' + si + ' has no points');
        s.points.forEach(function (p, pi) {
          xs.push(finite(p[0], 'PB.plot series ' + si + ' point ' + pi + ' x'));
          ys.push(finite(p[1], 'PB.plot series ' + si + ' point ' + pi + ' y'));
        });
      });
      var ax = o.x || {}, ay = o.y || {};
      var x0 = ax.min != null ? ax.min : Math.min.apply(null, xs), x1 = ax.max != null ? ax.max : Math.max.apply(null, xs);
      var y0 = ay.min != null ? ay.min : Math.min(0, Math.min.apply(null, ys)), y1 = ay.max != null ? ay.max : Math.max.apply(null, ys);
      if (x1 === x0) { x0 -= 1; x1 += 1; } if (y1 === y0) { y0 -= 1; y1 += 1; }
      if (ay.max == null) y1 += (y1 - y0) * 0.08;
      var L = 46, R = 14, B = ax.label ? 40 : 28;
      // The legend runs along the top of the plot, a single row over its top
      // edge, as it always has. On a narrow canvas (a phone) it wraps onto
      // more rows, and then it sits wholly above the plot; a canvas too short
      // to keep 80 px of plot under it grows. A label too long for a row of
      // its own is cut short with an ellipsis; the chart's name below still
      // carries all of it.
      var named = series.filter(function (s) { return s.label; }), KEY = '11.5px Inter, sans-serif';
      var keys = [], kx = L + 10, row = 0;
      named.forEach(function (s) {
        var text = fit(KEY, String(s.label), W - R - (L + 10) - 14), w = 14 + measure(KEY, text);
        if (kx > L + 10 && kx + w > W - R) { row++; kx = L + 10; }
        keys.push({ s: s, text: text, x: kx, row: row });
        kx += w + 12;
      });
      var T = row ? 32 + row * 16 : 14, own = H;
      if (row && H - T - B < 80) H = T + B + 80;
      var ctx = hiDPI(cv, W, H);
      if (H !== own) grown.set(cv, { from: own, style: cv.style.height }); else grown.delete(cv);
      var X = function (v) { return L + (v - x0) / (x1 - x0) * (W - L - R); };
      var Y = function (v) { return H - B - (v - y0) / (y1 - y0) * (H - T - B); };
      ctx.clearRect(0, 0, W, H);
      ctx.font = '11px Inter, sans-serif'; ctx.lineWidth = 1;
      niceTicks(y0, y1, 5).forEach(function (t) {
        ctx.strokeStyle = PB.color.grid; ctx.beginPath(); ctx.moveTo(L, Y(t)); ctx.lineTo(W - R, Y(t)); ctx.stroke();
        ctx.fillStyle = '#71717A'; ctx.textAlign = 'right'; ctx.textBaseline = 'middle'; ctx.fillText(label(t), L - 6, Y(t));
      });
      niceTicks(x0, x1, 6).forEach(function (t) {
        ctx.fillStyle = '#71717A'; ctx.textAlign = 'center'; ctx.textBaseline = 'top'; ctx.fillText(label(t), X(t), H - B + 6);
      });
      ctx.strokeStyle = '#A1A1AA'; ctx.beginPath(); ctx.moveTo(L, T); ctx.lineTo(L, H - B); ctx.lineTo(W - R, H - B); ctx.stroke();
      // Each axis label is centred on the plot, and cut short if it would run
      // off the canvas.
      if (ax.label) { var cx = (L + W - R) / 2; ctx.fillStyle = '#52525B'; ctx.textAlign = 'center'; ctx.fillText(fit(ctx.font, String(ax.label), 2 * Math.min(cx, W - cx) - 4), cx, H - 16); }
      if (ay.label) { var cy = (T + H - B) / 2; ctx.save(); ctx.translate(12, cy); ctx.rotate(-Math.PI / 2); ctx.fillStyle = '#52525B'; ctx.textAlign = 'center'; ctx.textBaseline = 'middle'; ctx.fillText(fit(ctx.font, String(ay.label), 2 * Math.min(cy, H - cy) - 4), 0, 0); ctx.restore(); }
      series.forEach(function (s, si) {
        var c = s.color || PB.color.series[si % PB.color.series.length], kind = s.kind || 'line';
        ctx.strokeStyle = c; ctx.fillStyle = c; ctx.lineWidth = 2;
        if (kind === 'bar') {
          var bw = Math.max(2, (W - L - R) / s.points.length * 0.7 / series.length);
          s.points.forEach(function (p) { var x = X(p[0]) - bw * series.length / 2 + bw * si; ctx.fillRect(x, Math.min(Y(p[1]), Y(Math.max(y0, 0))), bw - 1, Math.abs(Y(Math.max(y0, 0)) - Y(p[1]))); });
        } else if (kind === 'scatter') {
          s.points.forEach(function (p) { ctx.beginPath(); ctx.arc(X(p[0]), Y(p[1]), s.r || 3.5, 0, 7); ctx.fill(); });
        } else {
          ctx.beginPath(); s.points.forEach(function (p, i) { i ? ctx.lineTo(X(p[0]), Y(p[1])) : ctx.moveTo(X(p[0]), Y(p[1])); });
          if (kind === 'area') { ctx.lineTo(X(s.points[s.points.length - 1][0]), Y(Math.max(y0, 0))); ctx.lineTo(X(s.points[0][0]), Y(Math.max(y0, 0))); ctx.globalAlpha = 0.18; ctx.fill(); ctx.globalAlpha = 1; ctx.beginPath(); s.points.forEach(function (p, i) { i ? ctx.lineTo(X(p[0]), Y(p[1])) : ctx.moveTo(X(p[0]), Y(p[1])); }); }
          ctx.stroke();
        }
      });
      if (keys.length) {
        ctx.textAlign = 'left'; ctx.textBaseline = 'middle'; ctx.font = '11.5px Inter, sans-serif';
        keys.forEach(function (k) {
          var c = k.s.color || PB.color.series[series.indexOf(k.s) % PB.color.series.length];
          var top = 14 + k.row * 16;
          ctx.fillStyle = c; ctx.fillRect(k.x, top + 6, 10, 10); ctx.fillStyle = '#26262A'; ctx.fillText(k.text, k.x + 14, top + 11);
        });
      }
      var axes = ay.label && ax.label ? ay.label + ' against ' + ax.label : ay.label || ax.label;
      var lines = list(named.map(function (s) { return s.label; }));
      describe(cv, 'Chart' + (axes ? ' of ' + axes : '') + (lines ? ', showing ' + lines : ''));
      return { x: X, y: Y, ctx: ctx };
    },

    // A grid of numbers as coloured cells (white to orange), e.g. attention
    // weights. PB.heatmap(canvas, [[...], ...], {rows, cols, min, max, digits})
    heatmap: function (cv, m, o) {
      o = o || {};
      if (!m || !m.length || !m[0].length) throw new Error('PB.heatmap: empty matrix');
      var flat = [];
      m.forEach(function (r, i) { r.forEach(function (v, j) { flat.push(finite(v, 'PB.heatmap cell [' + i + '][' + j + ']')); }); });
      var lo = o.min != null ? o.min : Math.min.apply(null, flat), hi = o.max != null ? o.max : Math.max.apply(null, flat);
      var rows = o.rows || [], cols = o.cols || [], L = rows.length ? 70 : 8, T = cols.length ? 26 : 8;
      var W = cv.clientWidth || 600, cw = (W - L - 8) / m[0].length, ch = Math.min(44, cw);
      var H = o.height || (T + ch * m.length + 8), ctx = hiDPI(cv, W, H), font = '11px Inter, sans-serif';
      ctx.clearRect(0, 0, W, H); ctx.font = font;
      m.forEach(function (r, i) {
        r.forEach(function (v, j) {
          var t = hi === lo ? 0.5 : (v - lo) / (hi - lo);
          ctx.fillStyle = 'rgb(' + Math.round(255 - t * 39) + ',' + Math.round(255 - t * 165) + ',' + Math.round(255 - t * 207) + ')';
          ctx.fillRect(L + j * cw, T + i * ch, cw - 2, ch - 2);
          if (o.digits != null && cw > 28) {
            ctx.fillStyle = t > 0.6 ? '#fff' : '#26262A'; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
            ctx.fillText(v.toFixed(o.digits), L + j * cw + cw / 2 - 1, T + i * ch + ch / 2 - 1, cw - 6);
          }
        });
      });
      // A phone leaves each column a few pixels: a label is cut to its own
      // column, and the row labels to the margin, rather than run into the
      // next one or off the canvas.
      ctx.fillStyle = '#52525B';
      rows.forEach(function (s, i) { ctx.textAlign = 'right'; ctx.textBaseline = 'middle'; ctx.fillText(fit(font, String(s), L - 8), L - 6, T + i * ch + ch / 2); });
      cols.forEach(function (s, j) { ctx.textAlign = 'center'; ctx.textBaseline = 'bottom'; ctx.fillText(fit(font, String(s), cw - 4), L + j * cw + cw / 2, T - 6); });
      var r = list(rows.map(String)), k = list(cols.map(String));
      describe(cv, 'Heatmap of ' + m.length + ' rows by ' + m[0].length + ' columns' + (r ? '; rows ' + r : '') + (k ? '; columns ' + k : ''));
    },

    // Math in a lab: PB.tex(element, 'x^2', displayMode)
    tex: function (el, latex, display) {
      if (window.katex) window.katex.render(String(latex), el, { displayMode: !!display, throwOnError: false });
      else el.textContent = String(latex);
    },

    __run: function (fn) {
      try { fn(); post({ type: 'ready' }); }
      catch (e) {
        report(e && e.message ? e.message : e);
        document.getElementById('lab-root').innerHTML =
          '<div class="pb-fallback">This lab couldn’t load. The lesson above still explains the idea.</div>';
        post({ type: 'failed' });
      }
    }
  };
  window.PB = PB;

  // Self-test, run when the QA browser asks: work every control, then report
  // errors, blank canvases, controls that change nothing, and junk text.
  var wait = function (ms) { return new Promise(function (r) { setTimeout(r, ms); }); };
  var snap = function (cs) {
    return cs.map(function (c) {
      try {
        if (!c.width || !c.height) return 'zero';
        // On screen but collapsed to nothing: its buffer can still hold an
        // old drawing that nobody sees.
        if (c.getClientRects().length && (!c.clientWidth || !c.clientHeight)) return 'zero';
        var x = c.getContext('2d'); if (!x) return 'other';
        var d = x.getImageData(0, 0, c.width, c.height).data, h = 0, ink = 0;
        for (var i = 0; i < d.length; i += 16) { h = (h * 31 + d[i] + d[i + 1] * 3 + d[i + 2] * 7 + d[i + 3]) | 0; if (d[i + 3] > 0) ink++; }
        return ink ? String(h) : 'blank';
      } catch (e) { return 'other'; }
    });
  };
  var selftest = async function () {
    var cs = $$('canvas');
    await wait(150);
    var before = snap(cs), textBefore = document.body.innerText;
    var heights = function () { return cs.map(function (c) { return c.clientHeight; }); };
    // Canvas heights before and after a second redraw at the same control
    // setting. A control may legitimately resize a canvas; redrawing with
    // nothing changed must not.
    var pairs = [];
    // Wait, for at most `ms`, for CSS transitions and finite animations to run
    // out, so a canvas that is easing to a new height is not compared mid-way
    // (an infinite animation never ends).
    var settle = function (ms) {
      var running = document.getAnimations ? document.getAnimations().filter(function (an) {
        var t = an.effect && an.effect.getComputedTiming && an.effect.getComputedTiming();
        return t && t.iterations !== Infinity && an.playState === 'running';
      }) : [];
      return Promise.race([Promise.all(running.map(function (an) { return an.finished.catch(function () {}); })), wait(ms)]);
    };
    var again = async function (fire) { await settle(1000); var a = heights(); fire(); await wait(30); pairs.push([a, heights()]); };
    var input = function (el) { return function () { el.dispatchEvent(new Event('input', { bubbles: true })); el.dispatchEvent(new Event('change', { bubbles: true })); }; };
    var controls = $$('input[type=range],input[type=checkbox],input[type=radio],select,button:not([disabled])').slice(0, 40);
    // The page gives the whole test 25 s: stop working controls after 15 s so the
    // idle check and the final snapshot always fit.
    var deadline = Date.now() + 15000;
    for (var k = 0; k < controls.length; k++) {
      if (Date.now() > deadline) break;
      var el = controls[k];
      if (!el.isConnected) continue;
      if (el.type === 'range') {
        var lo = parseFloat(el.min || '0'), hi = parseFloat(el.max || '100');
        var vals = [lo, (lo + hi) / 2, hi];
        for (var j = 0; j < vals.length; j++) {
          if (Date.now() > deadline) break;
          el.value = vals[j];
          input(el)();
          await wait(30);
          await again(input(el));
        }
      } else if (el.tagName === 'SELECT') {
        // A long list gets an even spread of its options, first and last included.
        var count = el.options.length, step = Math.max(1, Math.ceil(count / 10)), picks = [];
        for (var o = 0; o < count; o += step) picks.push(o);
        if (count && picks[picks.length - 1] !== count - 1) picks.push(count - 1);
        for (var q = 0; q < picks.length; q++) { if (Date.now() > deadline) break; el.selectedIndex = picks[q]; input(el)(); await wait(30); await again(input(el)); }
      } else {
        el.click(); await wait(80);
        // A checkbox or radio redraws again on its events; a second click
        // on a button would be a new action.
        if (el.tagName === 'INPUT') await again(input(el));
      }
    }
    // Then watch it idle. A button can start an animation, and a lab with only
    // buttons has no other comparisons, so take three windows: one drop is a
    // canvas settling, a drop in two or more is one that shrinks on every redraw.
    // First let transitions run out, so a canvas that eases to a new height is
    // not mistaken for one that keeps shrinking.
    await settle(2500);
    await wait(250);
    for (var w = 0; w < 3; w++) { var a0 = heights(); await wait(250); pairs.push([a0, heights()]); }
    var after = snap(cs), textAfter = document.body.innerText;
    var blank = [];
    after.forEach(function (s, i) { if (s === 'blank' || s === 'zero') blank.push(i); });
    var changed = textAfter !== textBefore || after.some(function (s, i) { return s !== before[i]; });
    var bad = textAfter.match(/\bNaN\b|\bundefined\b|\bInfinity\b|\[object Object\]/g) || [];
    // A canvas that loses height more than once while nothing changed
    // shrinks on every redraw.
    var shrunk = [];
    cs.forEach(function (c, i) {
      var drops = pairs.filter(function (p) { return p[1][i] < p[0][i]; }).length;
      if (drops >= 2) shrunk.push(i);
    });
    return {
      errors: errors.slice(), canvases: cs.length, blank: blank, controls: controls.length,
      responsive: controls.length === 0 || changed, shrunk: shrunk,
      badText: bad.filter(function (v, i) { return bad.indexOf(v) === i; })
    };
  };
  addEventListener('message', function (e) {
    if (e.source !== parent || !e.data || e.data.pb !== 1 || e.data.type !== 'selftest') return;
    selftest().then(function (r) { post({ type: 'selftest', result: r }); },
                    function (err) { post({ type: 'selftest', result: { errors: [String(err)], crashed: true } }); });
  });

  // A lab's .note is the explanation that changes as the reader works the
  // controls, and a screen reader hears it through one polite live region.
  // A note is read when the reader's input changes it: one that had been
  // still and changes within a second of a key press, click or slider move.
  // It is read once it settles, 600 ms after its last change (10 s at most),
  // so a slider dragged or a run set going is read at the end and not at
  // every step. A note that changes by itself, like a running counter, is
  // never still for long enough to be taken for the reader's.
  // A lab can also change a note by putting in a new one: 14 of the 414
  // published labs redraw a panel with its note inside. A redraw puts back
  // every note in the panel, changed or not, so a note put in counts as
  // changed unless it is the same as one the redraw took out, or was only
  // moved.
  var narrate = function (root) {
    var live = document.createElement('div');
    live.className = 'pb-live'; live.setAttribute('role', 'status');
    document.body.appendChild(live);
    var touched = 0, first = 0, timer = 0, notes = [], last = new WeakMap();
    ['pointerdown', 'click', 'input', 'change', 'keydown'].forEach(function (t) {
      addEventListener(t, function () { touched = Date.now(); }, true);
    });
    // A copy keeps KaTeX's MathML, which is what a screen reader reads. Without
    // ids, classes or data attributes it can't be mistaken for the lab's own
    // elements, or updated by them: PB.bindSliders writes into every
    // [data-show] in the document, and would change the copy at once. And it
    // takes no keyboard focus: a note can hold a button or an input (2 of the
    // 670 published notes do), and its copy would be an invisible tab stop.
    var copy = function (el) {
      var c = el.cloneNode(true);
      [c].concat(Array.prototype.slice.call(c.querySelectorAll('*'))).forEach(function (n) {
        ['id', 'class', 'for', 'name'].forEach(function (a) { n.removeAttribute(a); });
        Array.prototype.slice.call(n.attributes).forEach(function (a) { if (a.name.indexOf('data-') === 0) n.removeAttribute(a.name); });
        n.setAttribute('tabindex', '-1');
      });
      return c;
    };
    // Emptied now and filled in a later task, so that a note reading the same
    // as the last one read is still a change, and is read again. A note that
    // is gone or hidden, itself or in a hidden panel, has no box and is not
    // read: some labs hide a note in the modes it doesn't apply to.
    var fill = 0;
    var say = function () {
      var copies = notes.filter(function (n) { return n.getClientRects().length; }).map(copy);
      notes = []; first = 0;
      live.textContent = '';
      clearTimeout(fill);
      fill = setTimeout(function () { copies.forEach(function (c) { live.appendChild(c); }); }, 100);
    };
    var notesIn = function (nodes) {
      var found = [];
      Array.prototype.slice.call(nodes).forEach(function (n) {
        if (n.nodeType === 1) found = found.concat(n.matches('.note') ? [n] : Array.prototype.slice.call(n.querySelectorAll('.note')));
      });
      return found;
    };
    new MutationObserver(function (records) {
      var now = Date.now(), moved = false, changed = [], put = [], taken = [];
      records.forEach(function (r) {
        var el = r.target.nodeType === 1 ? r.target : r.target.parentNode;
        var note = el && el.closest && el.closest('.note');
        if (note) changed.push(note);
        put = put.concat(notesIn(r.addedNodes));
        taken = taken.concat(notesIn(r.removedNodes));
      });
      // What a taken-out note looked like, unless it was put back in itself.
      var gone = taken.filter(function (n) { return put.indexOf(n) < 0; }).map(function (n) { return n.outerHTML; });
      put.forEach(function (n) {
        // Gone again, only moved, or inside a note that is read whole.
        if (!n.isConnected || taken.indexOf(n) >= 0 || n.parentElement.closest('.note')) return;
        var same = gone.indexOf(n.outerHTML);
        if (same >= 0) gone.splice(same, 1); else changed.push(n);
      });
      changed.forEach(function (note) {
        var still = now - (last.get(note) || 0) >= 600;
        last.set(note, now);
        if (notes.indexOf(note) >= 0) moved = true;
        else if (still && now - touched <= 1000) { notes.push(note); moved = true; }
      });
      if (!moved) return;
      if (!first) first = now;
      clearTimeout(timer);
      timer = setTimeout(say, Math.min(600, Math.max(0, first + 10000 - now)));
    }).observe(root, { subtree: true, childList: true, characterData: true });
  };

  addEventListener('DOMContentLoaded', function () {
    var root = document.getElementById('lab-root');
    var send = function () { post({ type: 'height', h: Math.ceil(root.getBoundingClientRect().height) + 4 }); };
    new ResizeObserver(send).observe(root);
    send();
    narrate(root);
  });
})();
