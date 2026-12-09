import { installDemoApi } from "./api";

installDemoApi();

const params = new URLSearchParams(window.location.search);
const requested = params.get("locale");
const locale = requested === "en-US" || requested === "pt-BR" ? requested : "zh-CN";
const theme = params.get("theme") === "default-light" ? "default-light" : "default-dark";

document.documentElement.dataset.platform = "macos";
document.title = "Grok BYOK";
localStorage.setItem("cursor-byok.locale", locale);
localStorage.setItem("cursor-byok.theme", theme);

void import("../index");
