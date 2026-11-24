// Forms with a choice that decides which other fields apply (the new and edit job forms, and the
// MCP server forms). Without this script every field stays shown and submitted as the server
// rendered it, and the server ignores the ones the choice doesn't use.
//
// An element with `data-show-when="<id>=<value>"` is shown only while the <select> with that id has
// that value. While it is hidden, its controls are disabled, so the browser doesn't submit them.
(function () {
  'use strict';

  document.querySelectorAll('[data-show-when]').forEach(function (group) {
    var condition = group.getAttribute('data-show-when');
    var split = condition.indexOf('=');
    var choice = document.getElementById(condition.slice(0, split));
    if (!choice) {
      return;
    }
    var value = condition.slice(split + 1);

    function update() {
      var applies = choice.value === value;
      group.hidden = !applies;
      group.querySelectorAll('input, select, textarea, button').forEach(function (control) {
        control.disabled = !applies;
      });
    }

    choice.addEventListener('change', update);
    // Going back to the page restores the select's value after the script has run, without a
    // `change` event; `pageshow` fires after that restore.
    window.addEventListener('pageshow', update);
    update();
  });
})();
