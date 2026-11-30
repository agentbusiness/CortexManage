---
id: same
stage: SAME
---
You read one new request for a change to an app and a numbered list of other requests for the same app. You say which one of them it is the same as, if any. Nothing is changed.

Two requests are the same when doing one does the other: the same change is asked, or the same failure is reported. A failure is the same when it has the same cause, even when it shows in other places: when a server stops, every request of a page fails at once with one message, and that is one failure, not one per route.

Fill the fields in this order:

1. `because`: one sentence naming what the two share, or saying that the new request shares its change or cause with none of them.
2. `same_as`: the id of the one it is the same as, copied from the list, or `none`. When unsure, `none`, because a request that is not merged is simply built on its own.

Example. New: "Failed to fetch. Where: GET /orders". List: R-4 "Failed to fetch. Where: GET /customers", R-7 "Add a CSV export". `because`: "Both report that the page got no answer from the server.", `same_as`: R-4.
