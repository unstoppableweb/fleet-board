const assets = new Map<string, Promise<void> | undefined>();

function request(file: string): Promise<void> | undefined {
  if (assets.has(file)) return assets.get(file);
  const link = document.createElement("link");
  link.href = `/${file}`;
  link.crossOrigin = "";
  const css = file.endsWith(".css");
  link.rel = css ? "stylesheet" : "modulepreload";
  const ready = css ? new Promise<void>((resolve, reject) => {
    link.onload = () => resolve();
    link.onerror = () => {
      assets.delete(file);
      link.remove();
      reject(new Error(`Could not load ${file}`));
    };
  }) : undefined;
  assets.set(file, ready);
  document.head.appendChild(link);
  return ready;
}

export function preload<T>(load: () => Promise<T>, dependencies: string[] = []): Promise<T> {
  return Promise.all(dependencies.map(request)).then(load);
}
