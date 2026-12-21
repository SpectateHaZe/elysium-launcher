// Generates a tiny pre-blurred ambient glow image once on a 48×48 offscreen canvas,
// eliminating expensive full-window 96px/48px GPU filter passes on every frame/scroll.
const cache = new Map<string, string>();

export function ambientGlow(src: string | null): Promise<string | null> {
  if (!src) return Promise.resolve(null);
  const hit = cache.get(src);
  if (hit) return Promise.resolve(hit);
  return new Promise((resolve) => {
    const img = new Image();
    img.crossOrigin = "anonymous";
    img.onload = () => {
      try {
        const size = 48;
        const canvas = document.createElement("canvas");
        canvas.width = size;
        canvas.height = size;
        const ctx = canvas.getContext("2d");
        if (!ctx) return resolve(null);
        ctx.filter = "blur(6px) saturate(1.45)";
        ctx.drawImage(img, -6, -6, size + 12, size + 12);
        const url = canvas.toDataURL("image/jpeg", 0.78);
        if (cache.size > 40) {
          const oldest = cache.keys().next().value;
          if (oldest) cache.delete(oldest);
        }
        cache.set(src, url);
        resolve(url);
      } catch {
        resolve(null);
      }
    };
    img.onerror = () => resolve(null);
    img.src = src;
  });
}
