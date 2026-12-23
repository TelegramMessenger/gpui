gpui: Return an error instead of panicking when `WindowHandle::entity`,
`WindowHandle::read_with` or `AnyWindowHandle::read` reads a window during its
own update.
