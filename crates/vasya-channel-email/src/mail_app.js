// Runs in `osascript -l JavaScript`. The request comes as JSON on stdin, never in the arguments
// (those are visible to every process of the computer); the answer is JSON on stdout.
//
// Only fast calls are used: whole columns of a mailbox at once, and `source()` for a letter.
// `content()` makes Mail render the letter and can take a minute.
ObjC.import('Foundation');

function run() {
  const input = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
  const text = $.NSString.alloc.initWithDataEncoding(input, $.NSUTF8StringEncoding);
  const request = JSON.parse(ObjC.unwrap(text));
  return JSON.stringify(operations[request.op](Application('Mail'), request));
}

const operations = {
  accounts(mail) {
    return mail.accounts()
      .filter((account) => account.enabled())
      .map((account) => ({ id: account.id(), name: account.name(), emails: account.emailAddresses() || [] }));
  },

  envelopes(mail, request) {
    const own = mail.accounts.byId(request.account).emailAddresses() || [];
    return { own, letters: ['INBOX', 'Sent'].flatMap((box) => letters(mail, request, box)) };
  },

  sources(mail, request) {
    const boxes = {};
    return request.letters.map(({ mailbox, id }) => {
      try {
        boxes[mailbox] = boxes[mailbox] || find(mail, request.account, mailbox);
        return boxes[mailbox].messages.byId(id).source().slice(0, request.max);
      } catch (_) {
        return null; // moved or deleted since the list was read
      }
    });
  },

  send(mail, request) {
    // Without an outgoing server Mail says "sent" and leaves the letter in Drafts.
    if (!mail.accounts.byId(request.account).deliveryAccount()) return 'no_server';
    const message = mail.OutgoingMessage({ subject: request.subject, content: request.text, visible: false });
    mail.outgoingMessages.push(message);
    message.sender = request.from;
    message.toRecipients.push(mail.ToRecipient({ address: request.to }));
    return message.send() === false ? 'refused' : 'sent';
  },
};

/** The account's own Inbox or Sent folder. Mail knows which one it is, whatever its name and language. */
function find(mail, account, box) {
  const all = box === 'Sent' ? mail.sentMailbox : mail.inbox;
  const own = all.mailboxes().find((mailbox) => mailbox.account.id() === account);
  if (own) return own;
  if (box === 'Sent') return null;
  return mail.accounts.byId(account).mailboxes.byName('INBOX');
}

function letters(mail, request, box) {
  const mailbox = find(mail, request.account, box);
  if (!mailbox) return [];
  const messages = mailbox.messages;
  const ids = messages.id();
  if (!ids.length) return [];
  const dates = messages.dateReceived();
  const senders = messages.sender();
  const subjects = messages.subject();
  // Reading recipients is the slow column. In the Inbox the sender is who the chat is with.
  const sent = box === 'Sent';
  const to = sent ? messages.toRecipients.address() : [];
  const names = sent ? messages.toRecipients.name() : [];
  // A sent letter can be there twice: the copy of Mail and, after a sync, the copy of the server.
  const copies = sent ? messages.messageId() : [];
  const last = new Map();
  copies.forEach((copy, i) => last.set(copy, Math.max(ids[i], last.get(copy) || 0)));
  return ids
    .map((id, i) => ({
      mailbox: box, id, date: dates[i] ? Math.floor(dates[i].getTime() / 1000) : 0,
      from: senders[i] || '', subject: subjects[i] || null, to: to[i] || [], names: names[i] || [],
    }))
    .filter((letter, i) => !copies[i] || last.get(copies[i]) === letter.id)
    .sort((a, b) => b.date - a.date)
    .slice(0, request.limit);
}
