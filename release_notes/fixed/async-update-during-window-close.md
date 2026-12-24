gpui: Reject asynchronous window handle updates once the platform has accepted
a close request, including while GPUI is still removing the window.
