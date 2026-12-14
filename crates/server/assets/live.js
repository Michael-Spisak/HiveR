// Live updates: the server sends a "tick" every few seconds. Panels refetch on it.
(function () {
  var dot = document.getElementById("live");
  function connect() {
    var es = new EventSource("/ui/events");
    es.onmessage = function () {
      if (dot) dot.className = "dot on";
      if (window.htmx) htmx.trigger(document.body, "tick");
    };
    es.onerror = function () {
      if (dot) dot.className = "dot";
      es.close();
      setTimeout(connect, 5000);
    };
  }
  connect();
})();
