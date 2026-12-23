gpui_platform_linux: Skip items that are not local files, such as `trash:///a.txt`,
when files are dropped on a window. They were reported as paths of files that don't
exist, here `/a.txt`.
