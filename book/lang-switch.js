// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

(() => {
    const rightButtons = document.querySelector(".right-buttons");
    if (!rightButtons) {
        return;
    }

    const isZh = document.documentElement.lang.toLowerCase().startsWith("zh");
    const root = typeof path_to_root === "string" ? path_to_root : "";
    const resolvedRoot = new URL(root || ".", window.location.href);
    const current = window.location.pathname;
    let targetPath;

    if (isZh) {
        const zhRoot = resolvedRoot.pathname;
        const rel = current.startsWith(zhRoot) ? current.slice(zhRoot.length) : "";
        const enRoot = zhRoot.replace(/zh\/$/, "");
        targetPath = enRoot + rel;
    } else {
        const enRoot = resolvedRoot.pathname;
        const rel = current.startsWith(enRoot) ? current.slice(enRoot.length) : "";
        targetPath = enRoot + "zh/" + rel;
    }

    const link = document.createElement("a");
    link.href = targetPath + window.location.search + window.location.hash;
    link.title = isZh ? "Switch to English" : "切换到中文";
    link.setAttribute("aria-label", link.title);
    link.className = "icon-button";
    link.style.padding = "0 8px";
    link.style.fontSize = "1.3rem";
    link.style.fontWeight = "600";
    link.textContent = isZh ? "EN" : "中文";
    rightButtons.prepend(link);
})();
