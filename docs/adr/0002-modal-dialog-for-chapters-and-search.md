# 使用 Webview 模态弹窗承载章节导航与全文搜索

OpenIDEA 插件设置页由静态 JSON Schema 表单渲染，无法在设置表单内部直接嵌入动态章节长列表或实时全文搜索结果。我们在插件设置页放置操作按钮（`[[contributes.settings.pages.actions]]`），同时配合底栏菜单与命令入口，一键呼出单个 Webview 模态弹窗（`[[contributes.dialogs]]`），内含章节目录与全文搜索双标签页，通过 `postMessage` 与 Rust 插件通信并支持按 `Esc` 立即关闭。我们未采用 `host::input` + `host::pick` 原生两步弹窗，因为单一模态弹窗能提供更流畅的实时搜索筛选、上下文高亮摘要与目录一键跳转体验。
