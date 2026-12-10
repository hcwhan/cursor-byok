import { installDemoApi } from "./api";
import { piDemoAuthParam } from "./pi";

installDemoApi();

const params = new URLSearchParams(window.location.search);
const requested = params.get("locale");
const locale = requested === "en-US" || requested === "pt-BR" ? requested : "zh-CN";
const theme = params.get("theme") === "default-light" ? "default-light" : "default-dark";

document.documentElement.dataset.platform = "macos";
document.title = "Grok BYOK";
const piLogin = params.get(piDemoAuthParam);
if (piLogin) {
  void import("./PiAuthorization").then(({ showDemoPiAuthorization }) => showDemoPiAuthorization(piLogin, theme));
} else {
  localStorage.setItem("cursor-byok.locale", locale);
  localStorage.setItem("cursor-byok.theme", theme);
  void import("../index");
}
