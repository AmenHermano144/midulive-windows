// Cabecera, enlace de descarga a la última versión publicada, botón de copiar
// el comando de Homebrew y animaciones al hacer scroll.

const REPO = "midudev/midulive";
const root = document.documentElement;

// La cabecera es transparente sobre la portada y se vuelve opaca al bajar.
const header = document.querySelector("[data-top]");
if (header) {
  const updateHeader = () => header.classList.toggle("scrolled", scrollY > 8);
  addEventListener("scroll", updateHeader, { passive: true });
  updateHeader();
}

// Enlace directo al zip de la última versión y su número. Si GitHub no
// responde, se quedan los enlaces a la página de la última release.
fetch(`https://api.github.com/repos/${REPO}/releases/latest`, { headers: { Accept: "application/vnd.github+json" } })
  .then((res) => (res.ok ? res.json() : Promise.reject(res.status)))
  .then((release) => {
    const zip = release.assets?.find((a) => a.name.endsWith("-macos-arm64.zip"));
    if (zip) for (const a of document.querySelectorAll("[data-download]")) a.href = zip.browser_download_url;
    const versionEl = document.querySelector("[data-version]");
    if (versionEl && release.tag_name) versionEl.textContent = release.tag_name.replace(/^v/, "");
  })
  .catch(() => {});

// Copiar el comando de Homebrew: el icono pasa a un check un momento.
const copyStatus = document.querySelector("[data-copy-status]");
for (const button of document.querySelectorAll("[data-copy]")) {
  let timer;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(button.dataset.copy);
    } catch {
      return;
    }
    button.classList.add("done");
    if (copyStatus) copyStatus.textContent = root.lang === "es" ? "Copiado" : "Copied";
    clearTimeout(timer);
    timer = setTimeout(() => {
      button.classList.remove("done");
      if (copyStatus) copyStatus.textContent = "";
    }, 1600);
  });
}

// Animaciones al hacer scroll: cada bloque entra una sola vez.
const reduced = matchMedia("(prefers-reduced-motion: reduce)").matches;

// Orden de encendido de los píxeles de cada icono: en diagonal desde arriba a la izquierda.
for (const icon of document.querySelectorAll(".px")) {
  for (const rect of icon.querySelectorAll("rect")) {
    rect.style.setProperty("--p", Number(rect.getAttribute("x")) + Number(rect.getAttribute("y")));
  }
}
document.querySelectorAll("[data-reveal-children] > *").forEach((el, i) => el.style.setProperty("--delay", `${(i % 3) * 110}ms`));
document.querySelectorAll(".metrics .metric").forEach((metric, row) => metric.style.setProperty("--row", row));

const targets = document.querySelectorAll("[data-reveal], [data-reveal-children] > *");
if (reduced || !("IntersectionObserver" in window)) {
  targets.forEach((el) => el.classList.add("in"));
} else {
  const observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        entry.target.classList.add("in");
        observer.unobserve(entry.target);
      }
    },
    { rootMargin: "0px 0px -12% 0px", threshold: 0.15 },
  );
  targets.forEach((el) => observer.observe(el));
}
