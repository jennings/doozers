// The chat page's message list: a chat opens at its newest message, and new messages keep the view
// at the bottom while the reader is at the bottom. A reader who scrolled up to older messages isn't
// moved. Sending a message takes the reader back to the bottom, where their own message and the
// reply appear. The view jumps and never animates, so `prefers-reduced-motion` needs no special
// case. Without this script a chat opens at its oldest message and stays where the reader leaves
// it.
(function () {
  'use strict';

  // How far from the bottom, in pixels, still counts as "at the bottom".
  var NEAR = 32;

  function init() {
    var list = document.getElementById('messages');
    if (!list) {
      return;
    }
    // True while the reader is at the bottom. Only a scroll by the reader changes it: when content
    // arrives the list is further from the bottom, but that doesn't mean the reader left it.
    var pinned = true;
    // Where the list was last scrolled to, by the reader or by `toBottom`.
    var last = 0;

    function toBottom() {
      list.scrollTop = list.scrollHeight;
      last = list.scrollTop;
    }
    function follow() {
      if (pinned) {
        toBottom();
      }
    }

    toBottom();
    list.addEventListener('scroll', function () {
      var top = list.scrollTop;
      var gap = list.scrollHeight - top - list.clientHeight;
      // Any scroll up leaves the bottom, however small: a reply being written scrolls the list down
      // again before a slow scroll gets further than `NEAR`.
      pinned = gap <= NEAR && (top >= last || gap < 1);
      last = top;
    });

    // htmx appends each message, and a reply that is still being written changes in place.
    new MutationObserver(follow).observe(list, {
      childList: true,
      subtree: true,
      characterData: true,
    });
    // An image that finishes loading makes its message taller. `load` doesn't bubble, so the
    // listener captures it.
    list.addEventListener('load', follow, true);
    window.addEventListener('load', follow);
    // The list gets shorter when the form under it grows, such as when it shows an error, and
    // taller when the window does.
    if (window.ResizeObserver) {
      new ResizeObserver(follow).observe(list);
    }

    // The compose form replaces itself after every post, so the listener sits on the document.
    document.addEventListener('submit', function (event) {
      if (event.target.id === 'compose') {
        pinned = true;
        toBottom();
      }
    });
  }

  // The page loads this script with `defer`, so the list is in the page by now.
  init();
})();
