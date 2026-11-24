// The time zone fields (/account and /admin/users/<id>): a button with `data-timezone-field="<id>"`
// fills the field with that id with the browser's own time zone, and the script adds the zone's
// name to the button's label. The button shows only when the zone is one of the field's list
// options: a browser can report a legacy name (`Asia/Calcutta`) that the server doesn't accept.
// Without this script, or in a browser whose zone isn't on the list, the button stays hidden and
// the field still takes any name from its list.
(function () {
  'use strict';

  var zone;
  try {
    zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  } catch (e) {
    return;
  }
  if (!zone) {
    return;
  }

  document.querySelectorAll('button[data-timezone-field]').forEach(function (button) {
    var field = document.getElementById(button.getAttribute('data-timezone-field'));
    if (
      !field ||
      (field.list &&
        !Array.prototype.some.call(field.list.options, function (option) {
          return option.value === zone;
        }))
    ) {
      return;
    }
    button.textContent += ' (' + zone + ')';
    button.hidden = false;
    button.addEventListener('click', function () {
      field.value = zone;
      field.focus();
    });
  });
})();
