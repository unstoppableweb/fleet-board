import { render } from "solid-js/web";
import { ACCESS_END_NOTICE, setAccessEndView } from "./accessEnd";
import { stripToken } from "./api/client";
import { App } from "./App";
import { installCopyRedaction } from "./copyRedaction";
import "./styles.css";

installCopyRedaction(document);
const root = document.getElementById("app");
if (root) {
  const dispose = render(() => <App />, root);
  setAccessEndView(() => {
    dispose();
    window.addEventListener("popstate", stripToken);
    window.addEventListener("hashchange", stripToken);
    root.setAttribute("role", "alert");
    root.textContent = ACCESS_END_NOTICE;
  });
}
