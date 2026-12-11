# 多显示区域配置：底栏与顶部/底部透明悬浮条

OpenIDEA `v0.1.59` 插件 API 未开放向主顶栏空白拖动区（`TitleBar`）或终端工具窗口标题栏写入动态文本的扩展点，仅提供原生状态栏与透明无焦点悬浮层（`[[contributes.overlays]]`）。我们在单级设置页新增 `displayArea` 枚举配置（`status-bar` 底栏默认、`top-overlay` 顶部悬浮条、`bottom-overlay` 底部悬浮条），由上下文键 `plugin.lizhian.fish-reader.overlay` 控制单个悬浮层挂载，并通过 `openidea.overlay.place` 在 `top-center` 与 `bottom-center` 间动态切换停靠点。切到悬浮条模式时，移除底栏的左右空白区与正文，仅保留底栏百分比菜单入口（欢迎语模式下同样隐藏）；悬浮条保持透明背景、零 hover 高亮、无 hover 提示与一致的左/中/右点击翻页及原生双击切换欢迎语交互，并通过设置页 `when` 条件仅在悬浮条模式下展示字体颜色（`color`）与透明度（`slider`）两项样式配置，避免底栏模式下出现无效设置项。
