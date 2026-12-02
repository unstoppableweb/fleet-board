import { render } from "solid-js/web";
import { App } from "./App";
import { installCopyRedaction } from "./copyRedaction";
import "./styles.css";

installCopyRedaction(document);
const root = document.getElementById("app");
if (root) render(() => <App />, root);
