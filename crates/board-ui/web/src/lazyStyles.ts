const assets: Record<string, Promise<void> | true> = Object.create(null);

function request(file: string): Promise<void> | true {
  const link = document.createElement("link");
  link.href = `/${file}`;
  link.crossOrigin = "";
  const css = file.endsWith(".css");
  link.rel = css ? "stylesheet" : "modulepreload";
  const ready: Promise<void> | true = css ? new Promise<void>((resolve, reject) => {
    link.onload = () => resolve();
    link.onerror = () => {
      delete assets[file];
      link.remove();
      reject(new Error(`Could not load ${file}`));
    };
  }) : true;
  document.head.append(link);
  return ready;
}

export function preload<T>(load: () => Promise<T>, dependencies: string[] = []): Promise<T> {
  return Promise.all([load(), ...dependencies.map((file) => assets[file] ??= request(file))]).then(([module]) => module);
}
