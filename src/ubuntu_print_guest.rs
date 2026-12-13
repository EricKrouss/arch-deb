// An IPP queue visible only to this display's Ubuntu user. No guest-selected
// destination, printer setting, or filename is passed to the Arch host.
pub(crate) const GUEST_SERVER: &str = r#"
import os
import re
import select
import socket
import stat
import struct
import sys
import tempfile
import time

MAX_PDF = 128 * 1024 * 1024
MAX_ATTRIBUTES = 64 * 1024
MAX_HEADERS = 8192
BLOCK = 64 * 1024
MAX_JOBS = 16
JOB_TTL = 120
NAME = b"Arch-DEB"
DISPLAY_NAME = b"Print on Arch"
QUEUE = b"/printers/" + NAME
PRINTER_URI = b"ipp://localhost" + QUEUE
PDF = b"application/pdf"
POST = re.compile(rb"POST (/|" + QUEUE + rb"|/jobs(?:/[1-9][0-9]{0,9})?) HTTP/1\.[01]")

PRINT_JOB = 0x0002
VALIDATE_JOB = 0x0004
CREATE_JOB = 0x0005
SEND_DOCUMENT = 0x0006
CANCEL_JOB = 0x0008
GET_JOB_ATTRIBUTES = 0x0009
GET_JOBS = 0x000A
GET_PRINTER_ATTRIBUTES = 0x000B
CUPS_GET_DEFAULT = 0x4001
CUPS_GET_PRINTERS = 0x4002
OPERATIONS = (
    PRINT_JOB, VALIDATE_JOB, CREATE_JOB, SEND_DOCUMENT, CANCEL_JOB,
    GET_JOB_ATTRIBUTES, GET_JOBS, GET_PRINTER_ATTRIBUTES,
    CUPS_GET_DEFAULT, CUPS_GET_PRINTERS,
)
OK = 0
BAD_REQUEST = 0x0400
NOT_FOUND = 0x0406
DOCUMENT_FORMAT_ERROR = 0x040A
UNSUPPORTED = 0x0501
BUSY = 0x0507


class InvalidRequest(Exception):
    pass


class HostClosed(Exception):
    pass


def integer(n):
    return struct.pack("!i", n)


def attribute(tag, name, *values):
    result = bytearray()
    for value in values:
        result += struct.pack("!BH", tag, len(name)) + name
        result += struct.pack("!H", len(value)) + value
        name = b""
    return bytes(result)


OPERATION_ATTRIBUTES = b"".join((
    attribute(0x47, b"attributes-charset", b"utf-8"),
    attribute(0x48, b"attributes-natural-language", b"en"),
))
PRINTER_ATTRIBUTES = b"".join((
    attribute(0x42, b"printer-name", NAME),
    attribute(0x41, b"printer-info", DISPLAY_NAME),
    attribute(0x41, b"printer-make-and-model", DISPLAY_NAME),
    attribute(0x45, b"printer-uri-supported", PRINTER_URI),
    attribute(0x44, b"uri-authentication-supported", b"none"),
    attribute(0x44, b"uri-security-supported", b"none"),
    attribute(0x44, b"ipp-versions-supported", b"1.1", b"2.0"),
    attribute(0x23, b"operations-supported", *(integer(n) for n in OPERATIONS)),
    attribute(0x47, b"charset-configured", b"utf-8"),
    attribute(0x47, b"charset-supported", b"utf-8"),
    attribute(0x48, b"natural-language-configured", b"en"),
    attribute(0x48, b"generated-natural-language-supported", b"en"),
    attribute(0x49, b"document-format-default", PDF),
    attribute(0x49, b"document-format-supported", PDF),
    attribute(0x44, b"compression-supported", b"none"),
    attribute(0x23, b"printer-state", integer(3)),
    attribute(0x44, b"printer-state-reasons", b"none"),
    attribute(0x22, b"printer-is-accepting-jobs", b"\x01"),
    attribute(0x21, b"queued-job-count", integer(0)),
    attribute(0x23, b"printer-type", integer(0)),
    attribute(0x44, b"media-default", b"iso_a4_210x297mm"),
    attribute(0x44, b"media-supported", b"iso_a4_210x297mm", b"na_letter_8.5x11in"),
    attribute(0x21, b"copies-default", integer(1)),
    attribute(0x33, b"copies-supported", integer(1) + integer(1)),
    attribute(0x22, b"color-supported", b"\x01"),
    attribute(0x44, b"sides-default", b"one-sided"),
    attribute(0x44, b"sides-supported", b"one-sided"),
))
# LibreOffice's CUPS backend requests a PPD when initializing its print
# settings. This static PDF queue description contains no filters to execute.
PPD = b'''*PPD-Adobe: "4.3"
*FormatVersion: "4.3"
*FileVersion: "1.0"
*LanguageVersion: English
*LanguageEncoding: ISOLatin1
*PCFileName: "ARCHDEB.PPD"
*Manufacturer: "Arch DEB"
*Product: "(Arch DEB Print)"
*ModelName: "Print on Arch"
*ShortNickName: "Print on Arch"
*NickName: "Print on Arch"
*PSVersion: "(3010.000) 0"
*LanguageLevel: "3"
*ColorDevice: True
*DefaultColorSpace: RGB
*FileSystem: False
*cupsVersion: 2.4
*cupsManualCopies: True
*cupsFilter2: "application/pdf application/pdf 0 -"
*OpenUI *PageSize/Page Size: PickOne
*OrderDependency: 10 AnySetup *PageSize
*DefaultPageSize: A4
*PageSize A4/A4: "<</PageSize[595 842]>>setpagedevice"
*PageSize Letter/Letter: "<</PageSize[612 792]>>setpagedevice"
*CloseUI: *PageSize
*OpenUI *PageRegion/Page Region: PickOne
*OrderDependency: 10 AnySetup *PageRegion
*DefaultPageRegion: A4
*PageRegion A4/A4: "<</PageSize[595 842]>>setpagedevice"
*PageRegion Letter/Letter: "<</PageSize[612 792]>>setpagedevice"
*CloseUI: *PageRegion
*DefaultImageableArea: A4
*ImageableArea A4/A4: "0 0 595 842"
*ImageableArea Letter/Letter: "0 0 612 792"
*DefaultPaperDimension: A4
*PaperDimension A4/A4: "595 842"
*PaperDimension Letter/Letter: "612 792"
'''


class Reader:
    def __init__(self, connection):
        self.connection = connection
        self.pending = bytearray()
        self.deadline = time.monotonic() + 45

    def receive(self):
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise InvalidRequest()
        self.connection.settimeout(remaining)
        data = self.connection.recv(BLOCK)
        if not data:
            raise InvalidRequest()
        self.pending.extend(data)

    def read(self, length):
        while len(self.pending) < length:
            self.receive()
        data = bytes(self.pending[:length])
        del self.pending[:length]
        return data

    def line(self, limit):
        while True:
            end = self.pending.find(b"\r\n")
            if 0 <= end <= limit:
                line = bytes(self.pending[:end])
                del self.pending[:end + 2]
                return line
            if len(self.pending) > limit + 1:
                raise InvalidRequest()
            self.receive()


def http_reply(connection, status, media_type, body):
    header = (
        b"HTTP/1.1 " + status + b"\r\nConnection: close\r\nContent-Type: " +
        media_type + b"\r\nContent-Length: " + str(len(body)).encode("ascii") +
        b"\r\n\r\n"
    )
    connection.sendall(header + body)


def headers(reader):
    request = reader.line(MAX_HEADERS)
    options = {}
    budget = MAX_HEADERS - len(request)
    while True:
        line = reader.line(budget)
        if not line:
            break
        budget -= len(line) + 2
        name, colon, value = line.partition(b":")
        name = name.lower()
        if budget < 0 or not colon or not re.fullmatch(rb"[a-z0-9-]+", name) or name in options:
            raise InvalidRequest()
        options[name] = value.strip(b" \t").lower()
    return request, options


def body_length(options):
    length = options.get(b"content-length")
    encoding = options.get(b"transfer-encoding")
    if length is None:
        if encoding != b"chunked":
            raise InvalidRequest()
        return None
    if encoding is not None or not re.fullmatch(rb"[0-9]{1,9}", length):
        raise InvalidRequest()
    length = int(length)
    if length < 9 or length > MAX_PDF + MAX_ATTRIBUTES:
        raise InvalidRequest()
    return length


def copy_chunks(reader, stream, size):
    if size is not None:
        for _ in range(size // BLOCK):
            stream.write(reader.read(BLOCK))
        stream.write(reader.read(size % BLOCK))
        return
    total = 0
    while True:
        chunk = reader.line(8)
        if not re.fullmatch(rb"[0-9a-fA-F]{1,8}", chunk):
            raise InvalidRequest()
        length = int(chunk, 16)
        total += length
        if total > MAX_PDF + MAX_ATTRIBUTES:
            raise InvalidRequest()
        for _ in range(length // BLOCK):
            stream.write(reader.read(BLOCK))
        stream.write(reader.read(length % BLOCK))
        if reader.read(2) != b"\r\n":
            raise InvalidRequest()
        if length == 0:
            return


def read_attributes(stream):
    attrs = {}
    group = None
    previous_name = b""
    while stream.tell() < MAX_ATTRIBUTES:
        tag = stream.read(1)
        if tag == b"\x03" and group is not None:
            return attrs
        if tag in (b"\x01", b"\x02"):
            if group is None and tag != b"\x01" or group is not None and tag != b"\x02":
                raise InvalidRequest()
            group = tag
            previous_name = b""
            continue
        if not tag or tag[0] < 0x10 or group is None:
            raise InvalidRequest()
        name_len = struct.unpack("!H", read_exact(stream, 2))[0]
        if name_len > 255:
            raise InvalidRequest()
        name = read_exact(stream, name_len) if name_len else previous_name
        if not name:
            raise InvalidRequest()
        value_len = struct.unpack("!H", read_exact(stream, 2))[0]
        if stream.tell() + value_len > MAX_ATTRIBUTES:
            raise InvalidRequest()
        value = read_exact(stream, value_len)
        if group == b"\x01" and name in (
            b"document-format", b"compression", b"printer-uri",
            b"job-uri", b"job-id", b"last-document",
        ):
            if name in attrs:
                raise InvalidRequest()
            attrs[name] = tag, value
        previous_name = name
    raise InvalidRequest()


def read_exact(stream, length):
    data = stream.read(length)
    if len(data) != length:
        raise InvalidRequest()
    return data


def job_attributes(job_id, state):
    job_uri = b"ipp://localhost/jobs/" + str(job_id).encode("ascii")
    return b"".join((
        attribute(0x21, b"job-id", integer(job_id)),
        attribute(0x45, b"job-uri", job_uri),
        attribute(0x23, b"job-state", integer(state)),
        attribute(0x44, b"job-state-reasons", b"none"),
    ))


def find_job(attrs, path):
    identity = attrs.get(b"job-id")
    if identity is not None:
        if identity[0] != b"\x21" or len(identity[1]) != 4:
            raise InvalidRequest()
        return struct.unpack("!i", identity[1])[0]
    uri = attrs.get(b"job-uri")
    if uri is not None:
        if uri[0] != b"\x45":
            raise InvalidRequest()
        match = re.fullmatch(rb"ipp://[^/]+(/jobs/[1-9][0-9]{0,9})", uri[1])
        if match is None:
            raise InvalidRequest()
        path = match[1]
    return int(path.split(b"/")[-1]) if path.startswith(b"/jobs/") else None


def pdf_format(attrs):
    return (
        attrs.get(b"document-format", (b"\x49", PDF)) in (
            (b"\x49", PDF), (b"\x49", b"application/octet-stream"),
        )
        and attrs.get(b"compression", (b"\x44", b"none")) == (b"\x44", b"none")
    )


def forward_pdf(stream, length):
    if not 8 <= length <= MAX_PDF:
        return DOCUMENT_FORMAT_ERROR
    prefix = stream.read(8)
    if not re.fullmatch(rb"%PDF-[12]\.[0-9]", prefix):
        return DOCUMENT_FORMAT_ERROR
    output = sys.stdout.buffer
    output.write(struct.pack("!Q", length))
    output.flush()
    preflight = sys.stdin.buffer.read(1)
    if preflight == b"\x00":
        return BUSY
    if preflight != b"\x01":
        raise HostClosed()
    output.write(prefix)
    remaining = length - len(prefix)
    while remaining:
        data = read_exact(stream, min(BLOCK, remaining))
        output.write(data)
        remaining -= len(data)
    output.flush()
    accepted = sys.stdin.buffer.read(1)
    if accepted == b"\x01":
        return OK
    if accepted == b"\x00":
        return BUSY
    raise HostClosed()


class Queue:
    def __init__(self):
        self.jobs = {}
        self.next_job = 1

    def new_job(self, state):
        job_id = self.next_job
        self.next_job = self.next_job % (2147483647 - 1) + 1
        self.jobs[job_id] = (state, time.monotonic() + JOB_TTL)
        return job_id

    def handle(self, operation, attrs, path, stream, length):
        now = time.monotonic()
        self.jobs = {
            job: value for job, value in self.jobs.items() if value[1] > now
        }
        printer = attrs.get(b"printer-uri")
        if printer is not None and (
            printer[0] != b"\x45" or not re.fullmatch(rb"ipp://[^/]+" + QUEUE, printer[1])
        ):
            return NOT_FOUND, b""
        if operation in (CUPS_GET_DEFAULT, CUPS_GET_PRINTERS, GET_PRINTER_ATTRIBUTES):
            return OK, b"\x04" + PRINTER_ATTRIBUTES
        if operation == GET_JOBS:
            return OK, b""
        if operation == VALIDATE_JOB:
            return OK if pdf_format(attrs) else DOCUMENT_FORMAT_ERROR, b""
        if operation in (CREATE_JOB, PRINT_JOB):
            if not pdf_format(attrs):
                return DOCUMENT_FORMAT_ERROR, b""
            if len(self.jobs) >= MAX_JOBS:
                return BUSY, b""
            if operation == PRINT_JOB:
                status = forward_pdf(stream, length)
                if status != OK:
                    return status, b""
            state = 9 if operation == PRINT_JOB else 3
            job = self.new_job(state)
            return OK, b"\x02" + job_attributes(job, state)
        if operation not in (SEND_DOCUMENT, GET_JOB_ATTRIBUTES, CANCEL_JOB):
            return UNSUPPORTED, b""
        job = find_job(attrs, path)
        if job not in self.jobs:
            return NOT_FOUND, b""
        state, expires = self.jobs[job]
        if operation == GET_JOB_ATTRIBUTES:
            return OK, b"\x02" + job_attributes(job, state)
        if state != 3:
            return BAD_REQUEST, b""
        if operation == CANCEL_JOB:
            self.jobs[job] = (7, expires)
            return OK, b""
        if attrs.get(b"last-document") != (b"\x22", b"\x01") or not pdf_format(attrs):
            return DOCUMENT_FORMAT_ERROR, b""
        status = forward_pdf(stream, length)
        if status != OK:
            return status, b""
        self.jobs[job] = (9, expires)
        return OK, b"\x02" + job_attributes(job, 9)


def serve_request(connection, queue):
    reader = Reader(connection)
    request, options = headers(reader)
    if request in (b"GET " + QUEUE + b".ppd HTTP/1.0", b"GET " + QUEUE + b".ppd HTTP/1.1"):
        http_reply(connection, b"200 OK", b"application/vnd.cups-ppd", PPD)
        return
    match = POST.fullmatch(request)
    if match is None or options.get(b"content-type") != b"application/ipp":
        raise InvalidRequest()
    size = body_length(options)
    if b"expect" in options:
        if options[b"expect"] != b"100-continue":
            raise InvalidRequest()
        connection.sendall(b"HTTP/1.1 100 Continue\r\n\r\n")
    with tempfile.TemporaryFile(dir=".") as stream:
        copy_chunks(reader, stream, size)
        body_size = stream.tell()
        stream.seek(0)
        version, operation, request_id = struct.unpack("!2sHI", read_exact(stream, 8))
        if version not in (b"\x01\x00", b"\x01\x01", b"\x02\x00", b"\x02\x01", b"\x02\x02"):
            raise InvalidRequest()
        attrs = read_attributes(stream)
        length = body_size - stream.tell()
        if length and operation not in (PRINT_JOB, SEND_DOCUMENT):
            raise InvalidRequest()
        status, groups = queue.handle(operation, attrs, match[1], stream, length)
    response = struct.pack("!2sHI", version, status, request_id)
    http_reply(connection, b"200 OK", b"application/ipp", response + b"\x01" +
               OPERATION_ATTRIBUTES + groups + b"\x03")


def main(path):
    parent, name = os.path.split(path)
    uid = os.getuid()
    if uid == 0 or os.getresuid() != (uid,) * 3 or not os.path.isabs(parent) or name != "print.sock":
        raise ValueError("Expected a private app-user printing endpoint")
    directory = os.open(parent, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        mode = os.fstat(directory)
        if mode.st_uid != uid or stat.S_IMODE(mode.st_mode) != 0o700:
            raise ValueError("Expected an app-owned private runtime directory")
        os.fchdir(directory)
    finally:
        os.close(directory)
    queue = Queue()
    os.umask(0o177)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(name)
        identity = os.lstat(name)
        try:
            listener.listen(4)
            sys.stdout.buffer.write(b"ADP1\n")
            sys.stdout.buffer.flush()
            while True:
                ready, _, _ = select.select([listener, sys.stdin.buffer], [], [])
                if sys.stdin.buffer in ready:
                    return
                connection, _ = listener.accept()
                with connection:
                    connection.settimeout(5)
                    _, peer_uid, _ = struct.unpack("=iII", connection.getsockopt(
                        socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("=iII"),
                    ))
                    if peer_uid != uid:
                        continue
                    try:
                        serve_request(connection, queue)
                    except InvalidRequest:
                        try:
                            http_reply(connection, b"400 Bad Request", b"text/plain", b"")
                        except OSError:
                            pass
                    except (ConnectionError, TimeoutError):
                        pass
        finally:
            try:
                current = os.lstat(name)
                if (current.st_dev, current.st_ino) == (identity.st_dev, identity.st_ino):
                    os.unlink(name)
            except FileNotFoundError:
                pass


try:
    main(sys.argv[1])
except (HostClosed, BrokenPipeError):
    pass
"#;
