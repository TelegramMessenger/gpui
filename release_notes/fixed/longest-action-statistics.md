gpui: Keep the five longest actions in `take_action_stats`. Actions shorter than
the first recorded one were dropped, and a new action could replace a longer one.
