// До первой отрисовки применяем ранее выбранную тему.
document.documentElement.dataset.theme = localStorage.getItem("dp_theme") || "alpine";
