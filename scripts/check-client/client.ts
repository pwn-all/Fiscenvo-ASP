// What docs/API.md says of the generated TypeScript client, tried on stub.py.
import {
  ArchiveAndUsageApi, Configuration, DocumentsApi, DocumentUpdatedEventFromJSON, DocumentUpdatedEventTypeEnum,
  JsonDocumentFromJSON, ParticipantsApi, type JsonDocument, type JsonDocumentItem, type JsonDocumentLine,
} from './asp-typescript';
import invoice from './invoice.json';
import description from './openapi.json';

function equal(...values: unknown[]) {
  const [got, want] = values.map((v) => JSON.stringify(v));
  if (got !== want) throw new Error(`${got} is not ${want}`);
}

async function main() {
  const config = new Configuration({ basePath: 'http://127.0.0.1:8080', accessToken: 'fasp_test_key' });
  const documents = new DocumentsApi(config);

  // An invoice of the JSON model, and one as UBL. A decimal is a string or a number.
  const name = 'Installation service';
  const item: JsonDocumentItem = { name, description: name, type: 'S', serviceAccountingCode: '998313' };
  const line: JsonDocumentLine = { quantity: 4, unitCode: 'HUR', price: '250', item, vat: { category: 'S', rate: 5 } };
  const jsonDocument: JsonDocument = { ...JsonDocumentFromJSON(invoice), lines: [line] };
  const sent = await documents.submitDocument({ contentType: 'application/json', jsonDocument, idempotencyKey: '1' });
  // (`null` itself: to JSON, which `equal` compares, a field that is missing here is null too.)
  equal([sent.status, sent.ftaState, sent.failure === null], ['submitted', 'pending', true]);
  await documents.submitDocument({ contentType: 'application/xml', body: '<Invoice/>' });
  equal(await documents.getDocumentXml({ id: sent.id }), '<Invoice/>');
  const receipt: string = await documents.getDocumentEvidence({ id: sent.id, accept: 'application/soap+xml' });
  equal(receipt, '<Envelope/>');

  // The next page, with the cursor of the last one.
  const { items, nextBefore, nextBeforeId } = await documents.listDocuments({ limit: 1 });
  equal(items[0]?.issueDate, sent.issueDate);
  equal((await documents.listDocuments({ before: nextBefore!, beforeId: nextBeforeId! })).items, []);

  // An answer of the sandbox, and the export: a line of JSON for each document.
  equal((await new ParticipantsApi(config).lookupParticipant({ participant: sent.receiver })).sandbox, true);
  const exported = await new ArchiveAndUsageApi(config).exportArchiveRaw({ from: '2026-12-01', to: '2027-01-01' });
  equal((await exported.raw.text()).trim().split('\n').length, 2);

  // The payload of a webhook event.
  const { example } = description.webhooks['document.updated'].post.requestBody.content['application/json'];
  const event = DocumentUpdatedEventFromJSON(example);
  equal([event.type, event.data.failure?.repair], [DocumentUpdatedEventTypeEnum.DocumentUpdated, 'credit_note']);
}

void main();
