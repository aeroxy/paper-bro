// paper-bro QA only: put in a lab's frame before the kit, and only on the
// pages browser QA builds (course.rs), never on a published one. It notes
// where canvas text lands, so QA (qa.rs) can ask a lab loaded at phone width
// which text runs off its canvas or is drawn over other text.
//
// A canvas keeps only its latest drawing: what was drawn in the last task
// that drew text on it, since the last time it was cleared whole or resized.
// Text from earlier redraws is no longer on screen, and an overlap with it
// would be made up. The kit's squeeze (labkit.js) wraps fillText after this
// does, so the width noted here is the one actually drawn.
(function () {
  var CTX = CanvasRenderingContext2D.prototype, drawn = new WeakMap(), task = 0, queued = false;
  var now = function () {
    if (!queued) { queued = true; task++; Promise.resolve().then(function () { queued = false; }); }
    return task;
  };
  var forget = function (c) { drawn.delete(c); };
  var texts = function (c) {
    var f = drawn.get(c), t = now();
    if (!f || f.task !== t) { f = { task: t, list: [] }; drawn.set(c, f); }
    return f.list;
  };
  ['width', 'height'].forEach(function (k) {
    var d = Object.getOwnPropertyDescriptor(HTMLCanvasElement.prototype, k);
    Object.defineProperty(HTMLCanvasElement.prototype, k, {
      configurable: true, enumerable: d.enumerable, get: d.get,
      set: function (v) { forget(this); d.set.call(this, v); }
    });
  });
  // Chrome writes a see-through color as rgba(…) or with a "/ alpha".
  var solid = function (color) { return color.indexOf('rgba(') !== 0 && color.indexOf('/') < 0; };
  // A gradient's stops can't be read back from it, so whether all of them
  // are opaque is noted as it is built, each read in Chrome's own spelling.
  // One with no stops paints nothing.
  var opaqueStops = new WeakMap(), probe = document.createElement('canvas').getContext('2d');
  var addStop = CanvasGradient.prototype.addColorStop;
  CanvasGradient.prototype.addColorStop = function (offset, color) {
    // The color is read once, so the stop the gradient gets is the one judged
    // here. A stop the gradient refuses (a bad color or offset) throws, and is
    // no stop.
    var css = String(color);
    var added = addStop.call(this, offset, css);
    try {
      probe.fillStyle = '#000';
      probe.fillStyle = css;
      opaqueStops.set(this, opaqueStops.get(this) !== false && solid(probe.fillStyle));
    } catch (e) {}
    return added;
  };
  // A clear, or a fill that paints over what is there, forgets the canvas's
  // text only when it covers the bitmap but for a 5% margin, through the
  // transform (turned or skewed too): each inner corner, taken back into the
  // rectangle's own space, falls inside it. A rectangle beside or past the
  // canvas hides none of the text, nor a fill it may show through: a
  // see-through color or gradient, a pattern, a filter.
  var inner = [[0.05, 0.05], [0.95, 0.05], [0.05, 0.95], [0.95, 0.95]];
  ['clearRect', 'fillRect'].forEach(function (name) {
    var paint = CTX[name];
    CTX[name] = function (x, y, w, h) {
      try {
        var c = this.canvas, fs = this.fillStyle;
        var opaque = typeof fs === 'string' ? solid(fs) : fs instanceof CanvasGradient && opaqueStops.get(fs) === true;
        var hides = name === 'clearRect' || (this.globalAlpha === 1 && this.globalCompositeOperation === 'source-over' &&
          (this.filter || 'none') === 'none' && opaque);
        // A rectangle with no area, or whose place or size isn't a finite
        // number, draws nothing.
        if (c && c.width && c.height && hides && +w && +h && isFinite(x) && isFinite(y) && isFinite(w) && isFinite(h)) {
          var back = this.getTransform().inverse();
          var covers = inner.every(function (k) {
            var p = back.transformPoint(new DOMPoint(k[0] * c.width, k[1] * c.height));
            return (p.x - x) * (p.x - x - w) <= 0 && (p.y - y) * (p.y - y - h) <= 0;
          });
          if (covers) forget(c);
        }
      } catch (e) {}
      return paint.apply(this, arguments);
    };
  });
  ['fillText', 'strokeText'].forEach(function (name) {
    var draw = CTX[name];
    CTX[name] = function (text, x, y, maxWidth) {
      try {
        var c = this.canvas, s = String(text);
        if (c && c.width && c.clientWidth && s.trim()) {
          var m = this.getTransform(), k = c.clientWidth / c.width, w = this.measureText(s).width;
          if (arguments.length > 3 && maxWidth !== undefined && w > maxWidth) w = maxWidth;
          var X = (m.a * x + m.c * y + m.e) * k, Y = (m.b * x + m.d * y + m.f) * k, wide = w * Math.abs(m.a) * k;
          var px = parseFloat((this.font.match(/([\d.]+)px/) || [0, 10])[1]) * Math.abs(m.d) * k;
          var a = this.textAlign, rtl = this.direction === 'rtl', b = this.textBaseline;
          if (a === 'start') a = rtl ? 'right' : 'left';
          else if (a === 'end') a = rtl ? 'left' : 'right';
          var l = a === 'center' ? X - wide / 2 : a === 'right' ? X - wide : X;
          var top = b === 'top' || b === 'hanging' ? Y : b === 'middle' ? Y - px / 2 : b === 'bottom' || b === 'ideographic' ? Y - px : Y - 0.8 * px;
          var list = texts(c);
          if (list.length < 4000) {
            list.push({ s: Array.from(s).slice(0, 40).join(''), l: l, r: l + wide, t: top, b: top + px, turned: !!(m.b || m.c) || m.a < 0 });
          }
        }
      } catch (e) {}
      return draw.apply(this, arguments);
    };
  });
  if (CTX.reset) {
    var reset = CTX.reset;
    CTX.reset = function () { forget(this.canvas); return reset.apply(this, arguments); };
  }

  // Each canvas on show with text past its left or right edge, or text over
  // other text (overlapping by more than 3 px across and 40% of the shorter
  // one's height). The same text drawn twice within 3 px is an outline or a
  // shadow, not two labels. Turned or mirrored text is left out: its box
  // isn't known.
  var check = function () {
    var all = Array.prototype.slice.call(document.querySelectorAll('canvas')), found = [];
    all.forEach(function (c, i) {
      var f = drawn.get(c), cw = c.clientWidth;
      if (!f || !cw || !c.getClientRects().length) return;
      // Every overlap is counted, but only the few shown are kept: thousands
      // of crowded labels would otherwise make millions of pairs.
      var L = f.list.filter(function (e) { return !e.turned; }), hit = [], hitN = 0;
      var off = L.filter(function (e) { return e.l < -2 || e.r > cw + 2; });
      for (var p = 0; p < L.length; p++) {
        for (var q = p + 1; q < L.length; q++) {
          var A = L[p], B = L[q];
          if (A.s === B.s && Math.abs(A.l - B.l) <= 3 && Math.abs(A.t - B.t) <= 3) continue;
          var ox = Math.min(A.r, B.r) - Math.max(A.l, B.l), oy = Math.min(A.b, B.b) - Math.max(A.t, B.t);
          if (ox > 3 && oy > 0.4 * Math.min(A.b - A.t, B.b - B.t)) {
            hitN++;
            if (hit.length < 4) hit.push([A.s, B.s]);
          }
        }
      }
      if (!off.length && !hitN) return;
      found.push({
        id: c.id, n: i + 1, width: Math.round(cw),
        off: off.slice(0, 4).map(function (e) { return { text: e.s, from: Math.round(e.l), to: Math.round(e.r) }; }),
        offN: off.length, hit: hit, hitN: hitN
      });
    });
    return { canvases: all.length, found: found };
  };
  addEventListener('message', function (e) {
    if (e.source !== parent || !e.data || e.data.pb !== 1 || e.data.type !== 'texts') return;
    var result;
    try { result = check(); } catch (err) { result = { error: String(err) }; }
    parent.postMessage({ pb: 1, type: 'texts', result: result }, '*');
  });
})();
