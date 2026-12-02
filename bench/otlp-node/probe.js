// Captures what the real OTel JS SDK puts on the wire.
const http = require('http');
const { diag, DiagConsoleLogger, DiagLogLevel } = require('@opentelemetry/api');
diag.setLogger(new DiagConsoleLogger(), DiagLogLevel.ALL);
const { LoggerProvider, SimpleLogRecordProcessor } = require('@opentelemetry/sdk-logs');
const { resourceFromAttributes } = require('@opentelemetry/resources');

const which = process.argv[2] || 'http';
const mod = { http: '@opentelemetry/exporter-logs-otlp-http',
              proto: '@opentelemetry/exporter-logs-otlp-proto' }[which];
const { OTLPLogExporter } = require(mod);

const srv = http.createServer((req, res) => {
  const chunks = [];
  req.on('data', c => chunks.push(c));
  req.on('end', () => {
    const body = Buffer.concat(chunks);
    console.log(`exporter: ${mod}`);
    console.log(`method  : ${req.method} ${req.url}`);
    console.log(`headers : ${JSON.stringify(req.headers, null, 0)}`);
    console.log(`body    : ${body.length} bytes`);
    const ct = req.headers['content-type'] || '';
    if (ct.includes('json')) {
      console.log('first 600 chars:\n' + body.toString('utf8').slice(0, 600));
    } else {
      console.log('first 64 bytes hex: ' + body.subarray(0, 64).toString('hex'));
    }
    res.writeHead(200, { 'Content-Type': ct.includes('json') ? 'application/json' : 'application/x-protobuf' });
    res.end(ct.includes('json') ? '{}' : Buffer.alloc(0));
    setTimeout(() => process.exit(0), 100);
  });
});

srv.listen(0, '127.0.0.1', async () => {
  const port = srv.address().port;
  const provider = new LoggerProvider({
    resource: resourceFromAttributes({ 'service.name': 'probe', 'host.name': 'node-probe' }),
    processors: [new SimpleLogRecordProcessor({
      exporter: new OTLPLogExporter({ url: `http://127.0.0.1:${port}/v1/logs` }) })],
  });
  const logger = provider.getLogger('probe-lib', '1.0.0');
  logger.emit({
    severityNumber: 9, severityText: 'INFO',
    body: 'user 4172 logged in from 10.0.0.9',
    attributes: { 'app.user_id': 4172, 'http.route': '/login', 'app.ok': true },
  });
  await provider.forceFlush();
  setTimeout(() => { console.error('TIMEOUT: nothing arrived'); process.exit(2); }, 8000);
});
