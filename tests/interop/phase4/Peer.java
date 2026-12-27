import com.helger.collection.commons.CommonsArrayList;
import com.helger.collection.commons.ICommonsList;
import com.helger.http.header.HttpHeaderMap;
import com.helger.base.io.iface.IHasInputStream;
import com.helger.mime.IMimeType;
import com.helger.peppolid.simple.participant.SimpleParticipantIdentifier;
import com.helger.phase4.CAS4;
import com.helger.phase4.attachment.AS4OutgoingAttachment;
import com.helger.phase4.attachment.IAS4IncomingAttachmentFactory;
import com.helger.phase4.attachment.WSS4JAttachment;
import com.helger.phase4.cef.Phase4CEFSender;
import com.helger.phase4.crypto.AS4CryptoFactoryInMemoryKeyStore;
import com.helger.phase4.crypto.ECryptoKeyIdentifierType;
import com.helger.phase4.ebms3header.Ebms3SignalMessage;
import com.helger.phase4.ebms3header.Ebms3UserMessage;
import com.helger.phase4.incoming.*;
import com.helger.phase4.incoming.crypto.AS4IncomingSecurityConfiguration;
import com.helger.phase4.incoming.spi.*;
import com.helger.phase4.messaging.*;
import com.helger.phase4.error.AS4ErrorList;
import com.helger.phase4.model.pmode.IPMode;
import com.helger.phase4.profile.cef.*;
import com.helger.web.scope.mgr.WebScopeManager;
import com.helger.web.scope.mgr.WebScoped;
import com.helger.servlet.mock.MockServletContext;
import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;
import java.io.*;
import java.net.*;
import java.nio.charset.*;
import java.nio.file.*;
import java.security.KeyStore;
import java.security.cert.X509Certificate;
import java.util.*;
import java.util.concurrent.Executors;
import org.w3c.dom.Node;

/** An access point of phase4 under its CEF profile (the EC's eDelivery AS4 1.x, four corners), for one interop test. */
public class Peer {
  static final char[] PASSWORD = "changeit".toCharArray();
  static volatile byte[] received = {};

  public static void main(String[] args) throws Exception {
    // The keys: ours under "peer", the other side's certificate under "other".
    KeyStore keys = KeyStore.getInstance(new File(args[0]), PASSWORD);
    var crypto = new AS4CryptoFactoryInMemoryKeyStore(keys, "peer", PASSWORD, keys);
    var other = (X509Certificate) keys.getCertificate("other");
    WebScopeManager.onGlobalBegin(MockServletContext.create());
    IPMode pmode = CEFPMode.createCEFPMode("phase4", "fiscenvo", null, AS4CEFProfileRegistarSPI.PMODE_ID_PROVIDER, false);

    HttpServer server = HttpServer.create(new InetSocketAddress(8080), 0);
    server.setExecutor(Executors.newCachedThreadPool());
    server.createContext("/as4", x -> {
      try (var scope = new WebScoped(); var handler = new AS4RequestHandler(AS4IncomingMessageMetadata.createForRequest())) {
        handler.setCryptoFactory(crypto);
        handler.setPModeResolver((id, service, action, from, to, agreement, address) -> pmode);
        handler.setIncomingProfileSelector(new AS4IncomingProfileSelectorConstant(AS4CEFProfileRegistarSPI.AS4_PROFILE_ID_FOUR_CORNER, true));
        handler.setIncomingAttachmentFactory(IAS4IncomingAttachmentFactory.DEFAULT_INSTANCE);
        handler.setIncomingSecurityConfiguration(AS4IncomingSecurityConfiguration.createDefaultInstance());
        handler.setIncomingReceiverConfiguration(new AS4IncomingReceiverConfiguration());
        handler.setProcessorSupplier(() -> new CommonsArrayList<IAS4IncomingMessageProcessorSPI>(new Store()));
        var headers = new HttpHeaderMap();
        x.getRequestHeaders().forEach((name, values) -> values.forEach(v -> headers.addHeader(name, v)));
        var response = new Response();
        handler.handleRequest(x.getRequestBody(), headers, response);
        answer(x, response.status, response.type, response.body);
      } catch (Exception e) {
        e.printStackTrace();
        answer(x, 500, "text/plain", e.toString().getBytes());
      }
    });
    server.createContext("/received", x -> answer(x, 200, "application/xml", received));
    // POST /send?url=…&key=ISSUER_SERIAL&gzip=true: the body, in a message to us; the answer is phase4's verdict.
    server.createContext("/send", x -> {
      Map<String, String> q = new HashMap<>();
      for (String p : x.getRequestURI().getRawQuery().split("&"))
        q.put(p.split("=")[0], URLDecoder.decode(p.split("=")[1], StandardCharsets.UTF_8));
      var problem = new StringBuilder();
      try (var scope = new WebScoped()) {
        var key = ECryptoKeyIdentifierType.valueOf(q.get("key"));
        var payload = AS4OutgoingAttachment.builder().data(x.getRequestBody().readAllBytes()).mimeTypeXML();
        if (q.get("gzip").equals("true"))
          payload.compressionGZIP();
        var id = Phase4CEFSender.IF;
        var result = Phase4CEFSender.builder()
            .cryptoFactory(crypto)
            .withSigningParams(p -> p.setKeyIdentifierType(key))
            .withCryptParams(p -> p.setKeyIdentifierType(key))
            .pmode(pmode)
            .agreementRef(CEFPMode.DEFAULT_AGREEMENT_ID)
            .documentTypeID(id.createDocumentTypeIdentifier(q.get("doctypeScheme"), q.get("doctype")))
            .processID(id.createProcessIdentifier(q.get("processScheme"), q.get("process")))
            .senderParticipantID(id.createParticipantIdentifier("iso6523-actorid-upis", q.get("sender")))
            .receiverParticipantID(id.createParticipantIdentifier("iso6523-actorid-upis", q.get("receiver")))
            .fromPartyID(new SimpleParticipantIdentifier("urn:oasis:names:tc:ebcore:partyid-type:unregistered", "phase4"))
            .fromRole(CAS4.DEFAULT_INITIATOR_URL)
            .toRole(CAS4.DEFAULT_RESPONDER_URL)
            .toPartyID(new SimpleParticipantIdentifier("urn:oasis:names:tc:ebcore:partyid-type:unregistered", "fiscenvo"))
            .receiverEndpointDetails(other, q.get("url"))
            .payload(payload)
            .rawResponseConsumer(r -> problem.append(new String(r.getResponseContent(), StandardCharsets.UTF_8)))
            .sendMessageAndCheckForReceipt(e -> problem.append(e));
        answer(x, 200, "text/plain", (result + " " + problem).getBytes());
      } catch (Exception e) {
        e.printStackTrace();
        answer(x, 500, "text/plain", e.toString().getBytes());
      }
    });
    server.start();
  }

  static void answer(HttpExchange x, int status, String type, byte[] body) throws IOException {
    x.getResponseHeaders().set("Content-Type", type);
    x.sendResponseHeaders(status, body.length == 0 ? -1 : body.length);
    if (body.length > 0)
      x.getResponseBody().write(body);
    x.close();
  }

  static class Response implements IAS4ResponseAbstraction {
    int status = 200;
    String type = "application/soap+xml";
    byte[] body = {};

    public void setContent(byte[] bytes, Charset charset) { body = bytes; }

    public void setContent(HttpHeaderMap headers, IHasInputStream in) {
      try { body = in.getInputStream().readAllBytes(); } catch (IOException e) { throw new UncheckedIOException(e); }
    }

    public void setMimeType(IMimeType mime) { type = mime.getAsString(); }

    public void setStatus(int code) { status = code; }
  }

  static class Store implements IAS4IncomingMessageProcessorSPI {
    public AS4MessageProcessorResult processAS4UserMessage(IAS4IncomingMessageMetadata metadata, HttpHeaderMap headers,
        Ebms3UserMessage message, IPMode pmode, Node soapBody, ICommonsList<WSS4JAttachment> attachments,
        IAS4IncomingMessageState state, AS4ErrorList errors) {
      try { received = attachments.getFirstOrNull().getSourceStream().readAllBytes(); } catch (IOException e) { throw new UncheckedIOException(e); }
      return AS4MessageProcessorResult.createSuccess();
    }

    public AS4SignalMessageProcessorResult processAS4SignalMessage(IAS4IncomingMessageMetadata metadata, HttpHeaderMap headers,
        Ebms3SignalMessage message, IPMode pmode, IAS4IncomingMessageState state, AS4ErrorList errors) {
      return AS4SignalMessageProcessorResult.createSuccess();
    }

    public void processAS4ResponseMessage(IAS4IncomingMessageMetadata metadata, IAS4IncomingMessageState state, String id,
        byte[] response, boolean available, AS4ErrorList errors) {}
  }
}
