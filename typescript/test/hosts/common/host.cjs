/** A CommonJS program with a private counter. */
require("../../../dist/index.js");
const http = require("node:http");

let limit = 3;
const seen = [];

function handle(request, response) {
  seen.push(request.url);
  response.end(seen.length > limit ? "too many" : `ok ${seen.length}`);
}

http.createServer(handle).listen(0, "127.0.0.1", function () {
  console.log(`listening on ${this.address().port}`);
});
