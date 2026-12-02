// Saves exactly what the real OTel JS SDK emits, as a test fixture.
const http = require('http');
const fs = require('fs');
const { LoggerProvider, SimpleLogRecordProcessor } = require('@opentelemetry/sdk-logs');
const { resourceFromAttributes } = require('@opentelemetry/resources');
const { OTLPLogExporter } = require('@opentelemetry/exporter-logs-otlp-http');

const out = process.argv[2];
const srv = http.createServer((req, res) => {
  const chunks = [];
  req.on('data', c => chunks.push(c));
  req.on('end', () => {
    fs.writeFileSync(out, Buffer.concat(chunks));
    fs.writeFileSync(out + '.headers', JSON.stringify(req.headers, null, 2));
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end('{}');
    console.log(`wrote ${out}`);
    setTimeout(() => process.exit(0), 50);
  });
});
srv.listen(0, '127.0.0.1', async () => {
  const provider = new LoggerProvider({
    resource: resourceFromAttributes({ 'service.name': 'checkout', 'host.name': 'node-a' }),
    processors: [new SimpleLogRecordProcessor({
      exporter: new OTLPLogExporter({ url: `http://127.0.0.1:${srv.address().port}/v1/logs` }) })],
  });
  const logger = provider.getLogger('my.app', '2.1.0');
  logger.emit({
    severityNumber: 9, severityText: 'INFO',
    body: 'user 4172 logged in from 10.0.0.9',
    attributes: {
      'app.user_id': 4172,            // int
      'http.route': '/login',         // string, and a semconv key
      'app.ok': true,                 // bool
      'app.latency': 12.5,            // double
      'app.tags': ['a', 'b'],         // array -> AttrValue::Other
    },
  });
  await provider.forceFlush();
  setTimeout(() => process.exit(2), 8000);
});
