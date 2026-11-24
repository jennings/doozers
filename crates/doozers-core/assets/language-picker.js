// The language and locale fields (/account and /admin/users/<id>): a button with
// `data-language-field="<id>"` fills the field with that id with the browser's own language, and
// the script adds the tag to the button's label. The button shows only when the browser's tag is
// well formed as the server requires (RFC 5646, with a 2 or 3 letter language). Without this script, or in a browser that
// reports nothing usable, the button stays hidden and the field still takes any tag.
(function () {
  'use strict';

  var tag = (navigator.languages && navigator.languages[0]) || navigator.language;
  var wellFormed =
    /^(?:[a-z]{2,3}(?:-[a-z]{3}){0,3}(?:-[a-z]{4})?(?:-(?:[a-z]{2}|[0-9]{3}))?(?:-(?:[a-z0-9]{5,8}|[0-9][a-z0-9]{3}))*(?:-[0-9a-wy-z](?:-[a-z0-9]{2,8})+)*(?:-x(?:-[a-z0-9]{1,8})+)?|x(?:-[a-z0-9]{1,8})+)$/i;
  if (!tag || tag.length > 35 || !wellFormed.test(tag)) {
    return;
  }

  document.querySelectorAll('button[data-language-field]').forEach(function (button) {
    var field = document.getElementById(button.getAttribute('data-language-field'));
    if (!field) {
      return;
    }
    button.textContent += ' (' + tag + ')';
    button.hidden = false;
    button.addEventListener('click', function () {
      field.value = tag;
      field.focus();
    });
  });
})();
