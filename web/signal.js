// Portada: el icono de Midulive dibujado en un panel de LEDs. Cada pocos
// segundos emite una onda hacia los lados, como sus arcos, y cada destino se
// pone en directo cuando le llega la primera.
//
// Va a 30 fps como mucho, sólo mientras la portada se ve y la pestaña está
// activa. Con «reducir movimiento» se dibuja un único fotograma.

(() => {
  const hero = document.querySelector("[data-signal]");
  const canvas = hero?.querySelector("canvas");
  const ctx = canvas?.getContext("2d");
  if (!ctx) return;

  const copy = hero.querySelector(".hero-copy");
  const list = hero.querySelector(".receivers");
  const receivers = [...hero.querySelectorAll("[data-receiver]")].map((el) => ({
    el,
    fx: Number(el.dataset.x), // fracción del medio ancho, con signo
    fy: Number(el.dataset.y), // filas por encima (-) o por debajo (+) del icono
    d: 0,
    live: false,
    hitUntil: 0,
  }));
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;

  // El icono de la app (scripts/make-icon.py): dos arcos a cada lado y el punto azul.
  const ART = [
    "..M...........M..",
    ".M.............M.",
    "M...L.......L...M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M...L.......L...M",
    ".M.............M.",
    "..M...........M..",
  ];
  const INK = { L: "#ededed", M: "#a3a3a8", B: "#57a8ff" };
  const UNLIT = "#0b0b0d";
  const WAVE = "#ededed";

  const R0 = 11.5; // las ondas nacen a dos celdas de los arcos grandes
  const EVERY = 2.6; // segundos entre ondas
  const CROSS = 3.1; // segundos que tarda una onda en llegar al borde
  const TAIL = 2.6; // estela de cada onda, en celdas
  const PEAK = 0.62; // brillo máximo de una onda: menos que los arcos del icono
  const START = 0.9; // primera onda, después de encenderse el icono
  const CONE = [0.42, 0.7]; // apertura, en radianes desde la horizontal
  const HEADER = 64;

  let dpr = 1;
  let pitch = 20;
  let cx = 0;
  let cy = 0;
  let maxD = 30;
  let speed = 8;
  let dot = 16; // lado de cada LED en píxeles del dispositivo
  let xs, ys, ds, amps; // celdas del panel (sin las del icono ni las de los destinos)
  let icon = [];
  let glow = null;
  const unlit = document.createElement("canvas");

  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
  const smooth = (a, b, v) => {
    const t = clamp((v - a) / (b - a), 0, 1);
    return t * t * (3 - 2 * t);
  };

  function layout() {
    const W = hero.clientWidth;
    const H = hero.clientHeight;
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    canvas.width = Math.round(W * dpr);
    canvas.height = Math.round(H * dpr);
    unlit.width = canvas.width;
    unlit.height = canvas.height;

    // El icono va centrado en el hueco entre la cabecera y el texto.
    const copyTop = copy.offsetTop;
    const bandTop = HEADER + 8;
    const bandBottom = copyTop - 28;
    const band = Math.max(bandBottom - bandTop, 120);
    // Unas 44 columnas a lo ancho, y que el icono (9 filas) quepa holgado en el hueco.
    pitch = clamp(Math.floor(Math.min(W / 44, band / 12)), 6, 20);
    dot = Math.max(2, Math.round(pitch * 0.82 * dpr));
    cx = W / 2;
    cy = Math.round(bandTop + band / 2);
    maxD = W / 2 / pitch + 1;
    speed = (maxD - R0) / CROSS;
    const tile = Math.max(28, Math.round(pitch * 2.2));
    hero.style.setProperty("--tile", `${tile}px`);
    hero.style.setProperty("--fade", `${copyTop}px`);

    // Los destinos, en una celda del panel y sin pisar el icono ni el texto.
    const half = W / 2 / pitch;
    const holes = [];
    for (const rx of receivers) {
      const w = rx.el.offsetWidth;
      const h = rx.el.offsetHeight;
      const minI = Math.ceil(8.5 + (w / 2 + 14) / pitch);
      const maxI = Math.max(minI, Math.floor((W / 2 - w / 2 - 10) / pitch));
      const minJ = Math.ceil((bandTop + tile / 2 - cy) / pitch);
      const maxJ = Math.max(minJ, Math.floor((bandBottom - h + tile / 2 - cy) / pitch));
      const j = clamp(rx.fy, minJ, maxJ);
      const side = Math.sign(rx.fx);
      const gap = pitch * 0.35;
      const box = (i) => {
        const x = cx + i * pitch;
        const y = cy + j * pitch;
        return [x - w / 2 - gap, y - tile / 2 - gap, x + w / 2 + gap, y - tile / 2 + h + gap];
      };
      const overlaps = (b) => holes.some((o) => b[0] < o[2] && b[2] > o[0] && b[1] < o[3] && b[3] > o[1]);
      // Si pisa a otro destino, se aleja del icono (o se acerca, si no cabe más fuera).
      const want = clamp(Math.round(Math.abs(rx.fx) * half), minI, maxI);
      const tries = [];
      for (let a = want; a <= maxI; a++) tries.push(a);
      for (let a = want - 1; a >= minI; a--) tries.push(a);
      const i = side * (tries.find((a) => !overlaps(box(side * a))) ?? want);
      const x = cx + i * pitch;
      const y = cy + j * pitch;
      rx.d = Math.hypot(i, j);
      rx.el.style.left = `${x}px`;
      rx.el.style.top = `${y}px`;
      holes.push(box(i));
    }
    list.classList.add("placed");

    const isIcon = (i, j) => ART[j + 4]?.[i + 8] && ART[j + 4][i + 8] !== ".";
    const inHole = (x, y) => {
      const r = pitch * 0.41;
      return holes.some(([x0, y0, x1, y1]) => x + r > x0 && x - r < x1 && y + r > y0 && y - r < y1);
    };
    const toDevice = (v) => Math.round(v * dpr - dot / 2);

    const X = [];
    const Y = [];
    const D = [];
    const A = [];
    const base = unlit.getContext("2d");
    base.clearRect(0, 0, unlit.width, unlit.height);
    base.fillStyle = UNLIT;
    const iMax = Math.ceil(cx / pitch) + 1;
    const jMin = -Math.floor((cy - HEADER + pitch) / pitch);
    const jMax = Math.ceil((copyTop + 100 - cy) / pitch);
    for (let j = jMin; j <= jMax; j++) {
      for (let i = -iMax; i <= iMax; i++) {
        const x = cx + i * pitch;
        const y = cy + j * pitch;
        if (inHole(x, y)) continue;
        base.fillRect(toDevice(x), toDevice(y), dot, dot);
        if (isIcon(i, j)) continue;
        const d = Math.hypot(i, j);
        const u = (d - R0) / (maxD - R0);
        const cone = 1 - smooth(CONE[0], CONE[1], Math.atan2(Math.abs(j), Math.abs(i)));
        const amp = d < R0 - 0.6 || u > 1 ? 0 : PEAK * cone * (0.18 + 0.82 * (1 - Math.max(u, 0)) ** 1.6);
        X.push(toDevice(x));
        Y.push(toDevice(y));
        D.push(d);
        A.push(amp);
      }
    }
    xs = Int32Array.from(X);
    ys = Int32Array.from(Y);
    ds = Float32Array.from(D);
    amps = Float32Array.from(A);

    // El icono se enciende del centro hacia fuera.
    icon = [];
    ART.forEach((row, r) =>
      [...row].forEach((ch, c) => {
        if (ch === ".") return;
        const i = c - 8;
        const j = r - 4;
        icon.push({ x: toDevice(cx + i * pitch), y: toDevice(cy + j * pitch), ink: INK[ch], at: 0.12 + Math.hypot(i, j) * 0.05 });
      }),
    );

    const gx = cx * dpr;
    const gy = cy * dpr;
    const gr = pitch * 4.5 * dpr;
    const gradient = ctx.createRadialGradient(gx, gy, 0, gx, gy, gr);
    gradient.addColorStop(0, "rgba(87, 168, 255, 0.55)");
    gradient.addColorStop(1, "rgba(87, 168, 255, 0)");
    glow = { gradient, x: gx - gr, y: gy - gr, size: gr * 2 };
  }

  const radius = (k, t) => R0 + speed * (t - START - k * EVERY);

  // Pointer: los LEDs cercanos al ratón se iluminan un poco.
  let pointer = null;
  let pointerAlpha = 0;
  hero.addEventListener(
    "pointermove",
    (e) => {
      if (e.pointerType !== "mouse") return;
      const r = canvas.getBoundingClientRect();
      pointer = { x: (e.clientX - r.left) * dpr, y: (e.clientY - r.top) * dpr, on: true };
    },
    { passive: true },
  );
  hero.addEventListener("pointerleave", () => pointer && (pointer.on = false));

  function draw(t) {
    // Sin tamaño (portada oculta o aún sin maquetar) no hay nada que pintar.
    if (!canvas.width || !canvas.height) return;
    ctx.globalAlpha = 1;
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(unlit, 0, 0);

    const waves = [];
    if (t >= START) {
      for (let k = Math.floor((t - START) / EVERY); k >= 0; k--) {
        const r = radius(k, t);
        if (r - TAIL > maxD) break;
        waves.push(r);
      }
    }

    const reach = pitch * dpr * 5;
    ctx.fillStyle = WAVE;
    for (let n = 0; n < xs.length; n++) {
      let v = 0;
      const amp = amps[n];
      if (amp > 0) {
        for (const r of waves) {
          const x = r - ds[n];
          if (x > -0.6 && x < TAIL) v += x < 0 ? 1 + x / 0.6 : (1 - x / TAIL) ** 2.4;
        }
        v *= amp;
      }
      if (pointerAlpha > 0.01) {
        const p = 1 - Math.hypot(xs[n] - pointer.x, ys[n] - pointer.y) / reach;
        if (p > 0) v += p * p * 0.3 * pointerAlpha;
      }
      if (v < 0.02) continue;
      ctx.globalAlpha = v > 1 ? 1 : v;
      ctx.fillRect(xs[n], ys[n], dot, dot);
    }

    // El punto azul late con cada onda.
    const lit = clamp((t - 0.12) / 0.3, 0, 1);
    const pulse = t >= START ? Math.exp(-((t - START) % EVERY) * 2.4) : 0;
    if (lit > 0) {
      ctx.globalCompositeOperation = "lighter";
      ctx.globalAlpha = lit * (0.35 + 0.65 * pulse);
      ctx.fillStyle = glow.gradient;
      ctx.fillRect(glow.x, glow.y, glow.size, glow.size);
      ctx.globalCompositeOperation = "source-over";
    }

    for (const c of icon) {
      const a = clamp((t - c.at) / 0.18, 0, 1);
      if (a === 0) continue;
      ctx.globalAlpha = a;
      ctx.fillStyle = c.ink;
      ctx.fillRect(c.x, c.y, dot, dot);
    }
    ctx.globalAlpha = 1;
  }

  function goLive(rx) {
    if (rx.live) return;
    rx.live = true;
    rx.el.classList.add("live");
  }

  // Reloj propio: se para con la animación y sigue donde estaba.
  let clock = 0;
  let lastFrame = 0;
  let raf = 0;
  let onScreen = true;

  function tick(now) {
    raf = requestAnimationFrame(tick);
    if (lastFrame && now - lastFrame < 1000 / 30 - 4) return;
    const prev = clock;
    clock += lastFrame ? Math.min(0.1, (now - lastFrame) / 1000) : 0;
    lastFrame = now;

    pointerAlpha += ((pointer?.on ? 1 : 0) - pointerAlpha) * 0.18;

    if (clock >= START) {
      const last = Math.floor((clock - START) / EVERY);
      for (let k = Math.max(0, last - 2); k <= last; k++) {
        const r0 = radius(k, prev);
        const r1 = radius(k, clock);
        for (const rx of receivers) {
          if (r0 < rx.d && rx.d <= r1) {
            goLive(rx);
            rx.el.classList.add("hit");
            rx.hitUntil = clock + 0.35;
          }
        }
      }
    }
    for (const rx of receivers) {
      if (rx.hitUntil && clock > rx.hitUntil) {
        rx.hitUntil = 0;
        rx.el.classList.remove("hit");
      }
    }
    draw(clock);
  }

  function run() {
    if (raf || still || !onScreen || document.hidden) return;
    lastFrame = 0;
    raf = requestAnimationFrame(tick);
  }

  function stop() {
    cancelAnimationFrame(raf);
    raf = 0;
  }

  // Un fotograma quieto: dos ondas a medio camino y todos en directo.
  const STILL_T = START + EVERY * 3 + CROSS * 0.45;

  let pending = 0;
  function relayout() {
    if (pending) return;
    pending = requestAnimationFrame(() => {
      pending = 0;
      layout();
      draw(still ? STILL_T : clock);
    });
  }

  layout();
  if (still) {
    receivers.forEach(goLive);
    draw(STILL_T);
  } else {
    draw(0);
    run();
    new IntersectionObserver(([entry]) => {
      onScreen = entry.isIntersecting;
      onScreen ? run() : stop();
    }).observe(hero);
    document.addEventListener("visibilitychange", () => (document.hidden ? stop() : run()));
  }

  new ResizeObserver(relayout).observe(copy);
  addEventListener("resize", relayout);
  document.fonts?.ready.then(relayout);
})();
