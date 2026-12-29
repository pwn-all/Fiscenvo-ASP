"""What docs/API.md says of the generated Python client, tried on stub.py."""
from datetime import date

from openapi_client import (ApiClient, ArchiveAndUsageApi, Configuration, DocumentsApi, JsonDocument,
                            JsonDocumentItem, JsonDocumentLine, JsonDocumentNumber, JsonDocumentVat, ParticipantsApi)

with ApiClient(Configuration(host="http://127.0.0.1:8080", access_token="fasp_test_key")) as client:
    documents = DocumentsApi(client)

    # An invoice of the JSON model, and one as UBL. A decimal is a string or a number.
    item = JsonDocumentItem(name="Installation service", description="Installation service", type="S",
                            service_accounting_code="998313")
    line = JsonDocumentLine(quantity=JsonDocumentNumber(4), unit_code="HUR", price=JsonDocumentNumber("250"), item=item,
                            vat=JsonDocumentVat(category="S", rate=JsonDocumentNumber(5)))
    invoice = JsonDocument.from_json(open("invoice.json").read())
    assert invoice
    invoice.lines = [line]
    sent = documents.submit_document_with_json(invoice, idempotency_key="1")
    assert (sent.status, sent.fta_state, sent.failure) == ("submitted", "pending", None), sent
    documents.submit_document_with_xml("<Invoice/>")
    # The generated client reads JSON; other answers come as they are.
    xml = documents.get_document_xml_without_preload_content(sent.id)
    assert (xml.status, xml.read()) == (200, b"<Invoice/>")
    receipt = documents.get_document_evidence_as_soap_without_preload_content(sent.id)
    assert (receipt.status, receipt.read()) == (200, b"<Envelope/>")

    # The next page, with the cursor of the last one.
    page = documents.list_documents(limit=1)
    assert page.items[0].issue_date == sent.issue_date
    assert documents.list_documents(before=page.next_before, before_id=page.next_before_id).items == []

    # An answer of the sandbox, and the export: a line of JSON for each document.
    assert ParticipantsApi(client).lookup_participant(sent.receiver).sandbox is True
    exported = ArchiveAndUsageApi(client).export_archive_without_preload_content(date(2026, 12, 1), date(2027, 1, 1))
    assert len(exported.read().splitlines()) == 2
