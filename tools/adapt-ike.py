#!/usr/bin/env python3
"""Apply D211 integration to a newly extracted, SHA-256 pinned strongSwan 6.2.0."""
from pathlib import Path
import shutil

native = Path(__file__).resolve().parents[1] / "native"
source = Path("src/libcharon")
aka = source / "plugins/eap_aka"
pcscf = source / "plugins/p_cscf/p_cscf_handler.c"


def change(p, anchor, replacement):
    p = Path(p)
    text = p.read_text()
    if text.count(anchor) != 1:
        raise SystemExit(f"Unexpected source version for {p.name}")
    p.write_text(text.replace(anchor, replacement))


shutil.copyfile(native / "ike_card.h", aka / "d211_card.h")
change(aka / "eap_aka_plugin.c", "#include <simaka_manager.h>",
       '#include <simaka_manager.h>\n#include "d211_card.h"')
change(aka / "eap_aka_plugin.c", 'lib->set(lib, "aka-manager", this->mgr);',
       '''lib->set(lib, "aka-manager", this->mgr);
    if (d211_fd("D211_USIM_FD") >= 0) {
        this->mgr->add_card(this->mgr, &d211_card);
    }''')

# TS 24.302 7.2.2.1: request the ims APN with the initial IDr. Leave the
# authenticated identity, gateway match and X.509 validation intact.
task = source / "sa/ikev2/tasks/ike_auth.c"
# Only explicitly opted-in RFC 5998 sessions advertise mutual EAP.
# The default profile always requires a valid certificate and initial AUTH.
change(task, '''		message->add_notify(message, FALSE, EAP_ONLY_AUTHENTICATION,
							chunk_empty);''',
       '''        cfg = get_auth_cfg(this, FALSE);
        if (!this->peer_cfg ||
            !streq(this->peer_cfg->get_name(this->peer_cfg), "d211-wifi") ||
            (cfg && (uintptr_t)cfg->get(cfg, AUTH_RULE_AUTH_CLASS) == AUTH_CLASS_EAP)) {
            message->add_notify(message, FALSE, EAP_ONLY_AUTHENTICATION, chunk_empty);
        }''')
# Reject an unexpected IDr before any SIM operation. Return an enum for
# diagnostics. Never log IDr, identity, authentication data or EAP contents.
change(task, '''				mutual_eap = TRUE;''',
       '''                if (this->peer_cfg &&
                    streq(this->peer_cfg->get_name(this->peer_cfg), "d211-wifi")) {
                    auth_cfg_t *want = get_auth_cfg(this, FALSE);
                    identification_t *expected = want ? want->get(want, AUTH_RULE_IDENTITY) : NULL;
                    eap_payload_t *eap = (eap_payload_t*)message->get_payload(message, PLV2_EAP);
                    if (!eap || eap->get_code(eap) != EAP_REQUEST) {
                        DBG1(DBG_IKE, "D211 peer has no EAP request");
                        goto peer_auth_failed;
                    }
                    if (!expected || !id->equals(id, expected)) {
                        host_t *peer = this->ike_sa->get_other_host(this->ike_sa);
                        if (id->get_type(id) == ID_FQDN &&
                            chunk_equals(id->get_encoding(id), chunk_from_str("ims"))) {
                            DBG1(DBG_IKE, "D211 peer returned APN identity");
                        } else if (id->get_type(id) == ID_IPV4_ADDR &&
                                   chunk_equals(id->get_encoding(id), peer->get_address(peer))) {
                            DBG1(DBG_IKE, "D211 peer returned gateway address");
                        } else {
                            DBG1(DBG_IKE, "D211 unexpected remote identity");
                        }
                        goto peer_auth_failed;
                    }
                }
                mutual_eap = TRUE;''')
text = task.read_text()
line = next(row for row in text.splitlines() if "PLV2_ID_RESPONDER, idr);" in row)
change(task, 'id_payload = id_payload_create_from_identification(\n' + line,
       '''if (first_auth && this->peer_cfg &&
                    streq(this->peer_cfg->get_name(this->peer_cfg), "d211-wifi")) {
                    identification_t *apn = identification_create_from_string("@ims");
                    id_payload = id_payload_create_from_identification(PLV2_ID_RESPONDER, apn);
                    apn->destroy(apn);
                } else {
                    id_payload = id_payload_create_from_identification(PLV2_ID_RESPONDER, idr);
                }''')

# A peer address is NOT a journal event. The private collector keeps it in
# memory until IKE authentication and the child SA have both succeeded.
change(pcscf, "#include <networking/host.h>",
       "#include <networking/host.h>\n#include <sys/socket.h>\n#include <stdlib.h>")
change(pcscf, 'DBG1(DBG_CFG, "received P-CSCF server IP %H", server);',
       '''if (streq(ike_sa->get_name(ike_sa), "d211-wifi")) {
                const char *v = getenv("D211_PROXY_FD");
                char *end = NULL;
                long fd = v ? strtol(v, &end, 10) : -1;
                int kind = 0;
                socklen_t len = sizeof(kind);
                if (fd < 3 || fd > 65535 || !end || *end || data.len != 16 ||
                    getsockopt(fd, SOL_SOCKET, SO_TYPE, &kind, &len) ||
                    kind != SOCK_SEQPACKET ||
                    send(fd, data.ptr, data.len, MSG_NOSIGNAL | MSG_DONTWAIT) != data.len) {
                    server->destroy(server);
                    return FALSE;
                }
            }''')

# Request the gateway certificate per TS 33.402. An empty X.509 CERTREQ
# (RFC 7296 section 3.7) requests a certificate without enumerating the
# user's entire system CA set on the air. Authentication is still pinned
# to the operator FQDN and checked against the local trust roots.
pre = source / "sa/ikev2/tasks/ike_cert_pre.c"
change(pre, '\t\tif (!req)\n\t\t{\n\t\t\t/* otherwise add all trusted CA certificates */',
       '''        if (!req && peer_cfg && streq(peer_cfg->get_name(peer_cfg), "d211-wifi")) {
            req = certreq_payload_create_type(CERT_X509);
        }
        if (!req)
        {
            /* otherwise add all trusted CA certificates */''')
