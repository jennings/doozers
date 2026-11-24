// The times of the pages: every `<time datetime="<RFC 3339>" data-absolute="<text>"
// data-now="<RFC 3339>">` reads "5 minutes ago" or "in 2 hours" while it is within 24 hours of now,
// and its absolute text, written by the server in the reader's time zone and formats, otherwise.
// This script keeps that true as the page stays open: it recomputes every minute from `datetime`,
// and for times that arrive later, such as a chat-list update. Without it the text the server wrote
// stays, which was right when the page loaded. The wording mirrors `time_format.rs`
// (`TimeStyle::relative`).
//
// "Now" is the browser's clock moved by how far it was from the server's when the newest element
// arrived (`data-now`), so a browser whose clock is wrong still agrees with the server.
(function () {
  'use strict';

  var MINUTE = 60 * 1000;
  var HOUR = 60 * MINUTE;
  var DAY = 24 * HOUR;

  // The server's time minus the browser's, in milliseconds, as of the newest element seen.
  var skew = 0;

  function plural(count, unit) {
    return count + ' ' + unit + (count === 1 ? '' : 's');
  }

  // The relative text of a time `delta` milliseconds from now (negative: in the past), or null
  // when it is 24 hours or more away.
  function relative(delta) {
    var ahead = delta > 0;
    var span = Math.abs(delta);
    if (span >= DAY) {
      return null;
    }
    if (span < MINUTE) {
      return ahead ? 'in less than a minute' : 'just now';
    }
    var text;
    if (span < HOUR) {
      text = plural(Math.floor(span / MINUTE), 'minute');
    } else {
      text = plural(Math.floor(span / HOUR), 'hour');
    }
    return ahead ? 'in ' + text : text + ' ago';
  }

  function update(element, now) {
    var at = Date.parse(element.getAttribute('datetime'));
    var absolute = element.getAttribute('data-absolute');
    if (isNaN(at) || absolute === null) {
      return;
    }
    var text = relative(at - now);
    if (text === null) {
      text = absolute;
    }
    if (element.textContent !== text) {
      element.textContent = text;
    }
  }

  // Takes the clock offset from the elements of `root` the server just wrote, which are the ones
  // that have not been updated yet.
  function learn(element) {
    var served = Date.parse(element.getAttribute('data-now'));
    if (!isNaN(served) && !element.hasAttribute('data-seen')) {
      skew = served - Date.now();
    }
    element.setAttribute('data-seen', '');
  }

  function refresh(root) {
    var elements = [];
    if (root.matches && root.matches('time[data-absolute]')) {
      elements.push(root);
    }
    if (root.querySelectorAll) {
      root.querySelectorAll('time[data-absolute]').forEach(function (element) {
        elements.push(element);
      });
    }
    elements.forEach(learn);
    var now = Date.now() + skew;
    elements.forEach(function (element) {
      update(element, now);
    });
  }

  function start() {
    refresh(document);
    setInterval(function () {
      refresh(document);
    }, MINUTE);
    // Times that arrive after the page loaded, from an `htmx` swap or a live update.
    new MutationObserver(function (mutations) {
      mutations.forEach(function (mutation) {
        mutation.addedNodes.forEach(function (node) {
          if (node.nodeType === 1) {
            refresh(node);
          }
        });
      });
    }).observe(document.body, { childList: true, subtree: true });
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', start);
  } else {
    start();
  }
})();
