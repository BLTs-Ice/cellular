/* SPDX-License-Identifier: GPL-2.0-or-later
 * Endpoint for strongSwan's SIM/AKA manager. The cellular service
 * hands out just one inherited connection for this IKE session. No card
 * credentials on the command line, in files, or reachable by another client.
 */
#include <simaka_card.h>
#include <poll.h>
#include <sys/socket.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

static int cellular_fd(const char *name)
{
    const char *v = getenv(name);
    char *end = NULL;
    int type;
    socklen_t len = sizeof(type);
    if (!v || !*v) return -1;
    long fd = strtol(v, &end, 10);
    if (*end || fd < 3 || fd > 65535 ||
        getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &len) || type != SOCK_SEQPACKET)
        return -1;
    len = sizeof(type);
    if (getsockopt(fd, SOL_SOCKET, SO_DOMAIN, &type, &len) || type != AF_UNIX) return -1;
    return (int)fd;
}

static status_t cellular_usim(simaka_card_t *card, identification_t *id,
                              char rand[AKA_RAND_LEN], char autn[AKA_AUTN_LEN],
                              char ck[AKA_CK_LEN], char ik[AKA_IK_LEN],
                              char res[AKA_RES_MAX], int *res_len)
{
    int fd = cellular_fd("CELLULAR_USIM_FD");
    unsigned char msg[32], reply[49];
    status_t ok = FAILED;
    struct pollfd wait = {.fd = fd, .events = POLLIN};
    if (fd < 0 || !id || id->get_type(id) != ID_RFC822_ADDR)
        return FAILED;
    chunk_t nai = id->get_encoding(id);
    /* The service sends the expected SIM-derived identity over this
     * private one-use channel. Check the complete NAI, including the realm. */
    unsigned char expected[96];
    ssize_t n = recv(fd, expected, sizeof(expected), MSG_DONTWAIT | MSG_TRUNC);
    bool match = n > 0 && (size_t)n <= sizeof(expected) &&
                 (size_t)n == nai.len && nai.ptr && !memcmp(nai.ptr, expected, nai.len);
    explicit_bzero(expected, sizeof(expected));
    if (!match) return FAILED;

    memcpy(msg, rand, 16);
    memcpy(msg + 16, autn, 16);
    if (send(fd, msg, sizeof(msg), MSG_NOSIGNAL) == sizeof(msg) &&
        poll(&wait, 1, 14000) > 0 && (wait.revents & POLLIN)) {
        ssize_t n = recv(fd, reply, sizeof(reply), MSG_TRUNC);
        if (n >= 36 && n <= 48 && n - 32 <= AKA_RES_MAX) {
            *res_len = (int)n - 32;
            memcpy(res, reply, *res_len);
            memcpy(ck, reply + *res_len, 16);
            memcpy(ik, reply + *res_len + 16, 16);
            ok = SUCCESS;
        }
    }
    explicit_bzero(msg, sizeof(msg));
    explicit_bzero(reply, sizeof(reply));
    return ok;
}

static simaka_card_t cellular_card = {
    .get_triplet = (void*)return_false,
    .get_quintuplet = cellular_usim,
    .resync = (void*)return_false,
    .get_pseudonym = (void*)return_null,
    .set_pseudonym = (void*)nop,
    .get_reauth = (void*)return_null,
    .set_reauth = (void*)nop,
};
