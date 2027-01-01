/*
  AtomicDB v2 (not part of Fairy-Stockfish): stream-free stand-ins for the
  std::istringstream that Position::set parses a FEN with and the
  std::ostringstream that Position::fen writes one with.

  Why.  With the Microsoft C++ library every iostream construction builds a
  std::locale under the process-wide locale lock, and every formatted
  extraction or insertion of a number (and every whitespace skip) calls
  std::use_facet, which takes that lock again.  Position::set and
  Position::fen are called once per position by the AtomicDB shim, so with
  several threads they serialise on one lock: 8 threads proved mates slower
  than 1 (crates/av2-chess/examples/proof_threads.rs).  These classes keep
  no shared state.

  What they must do: exactly what the standard streams do for the operations
  position.cpp uses, including their failure states (an input that fails
  part-way leaves the same fields set), with the classic "C" locale that is
  the only global locale the shim ever has:

    FenIn:  >> unsigned char (honours skipws/noskipws), >> int (decimal,
            optional sign, skipws), >> std::skipws / std::noskipws, peek(),
            putback(c), and the stream's truth value (!fail()).
    FenOut: << for char, C strings, std::string and integers (decimal, as
            ostream prints them with default flags), str().

  The standard's rules followed below are those of [istream.sentry],
  [istream.unformatted] (peek, putback: C++11 putback first clears eofbit)
  and [facet.num.get.virtuals] (stage 3: no digits -> 0 and failbit, out of
  range -> the nearest limit and failbit, end of input reached -> eofbit).
  Evidence: crates/av2-chess/examples/equiv.rs (v1's own pyffish outputs) and
  examples/fen_dump.rs (this build against one with the standard streams, on
  fuzzed inputs that pass the gates): see ../VENDOR.md.
*/

#ifndef AV2_FENIO_H_INCLUDED
#define AV2_FENIO_H_INCLUDED

#include <climits>
#include <cstdio>
#include <ios>
#include <string>
#include <type_traits>

namespace Stockfish {

class FenIn {
public:
  explicit FenIn(const std::string& s) : buf(s), pos(0) {}

  explicit operator bool() const { return !failed; }
  bool operator!() const { return failed; }
  bool good() const { return !failed && !eof; }
  bool fail() const { return failed; }
  bool is_eof() const { return eof; }

  // std::skipws / std::noskipws.
  FenIn& operator>>(std::ios_base& (*manip)(std::ios_base&)) {
    if (manip == static_cast<std::ios_base& (*)(std::ios_base&)>(std::skipws))
        skip = true;
    else if (manip == static_cast<std::ios_base& (*)(std::ios_base&)>(std::noskipws))
        skip = false;
    return *this;
  }

  // operator>>(istream&, unsigned char&): a formatted input of one character.
  FenIn& operator>>(unsigned char& c) {
    if (!sentry(skip))
        return *this;
    if (pos == buf.size())
    {
        eof = failed = true;
        return *this;
    }
    c = static_cast<unsigned char>(buf[pos++]);
    return *this;
  }

  // num_get for a signed int (decimal: the stream's default basefield).
  FenIn& operator>>(int& v) {
    if (!sentry(skip))
        return *this;
    bool neg = false;
    size_t i = pos;
    if (i < buf.size() && (buf[i] == '+' || buf[i] == '-'))
    {
        neg = buf[i] == '-';
        ++i;
    }
    size_t digits = 0;
    // Accumulate in an unsigned type wide enough to see an overflow.
    unsigned long long acc = 0;
    bool overflow = false;
    while (i < buf.size() && buf[i] >= '0' && buf[i] <= '9')
    {
        if (!overflow)
        {
            acc = acc * 10 + unsigned(buf[i] - '0');
            if (acc > (unsigned long long)INT_MAX + 1)
                overflow = true;
        }
        ++i;
        ++digits;
    }
    pos = i;
    if (pos == buf.size())
        eof = true;
    if (digits == 0)
    {
        v = 0;
        failed = true;
        return *this;
    }
    if (overflow || (!neg && acc > (unsigned long long)INT_MAX))
    {
        v = neg ? INT_MIN : INT_MAX;
        failed = true;
        return *this;
    }
    v = neg ? int(-(long long)acc) : int(acc);
    return *this;
  }

  // An unformatted input: a failing sentry sets failbit.
  int peek() {
    if (!sentry(false))
        return EOF;
    if (pos == buf.size())
    {
        eof = true;
        return EOF;
    }
    return static_cast<unsigned char>(buf[pos]);
  }

  FenIn& putback(char c) {
    eof = false;
    if (!sentry(false))
        return *this;
    // A stringbuf opened for input only: the character must be the one
    // just read; otherwise pbackfail fails and the stream goes bad.
    if (pos > 0 && buf[pos - 1] == c)
        --pos;
    else
        failed = true;  // badbit: fail() is true and nothing reads again
    return *this;
  }

private:
  // [istream.sentry]: not good -> failbit; with skipping, skip the classic
  // locale's white space, and reaching the end sets eofbit and failbit.
  bool sentry(bool skipping) {
    if (!good())
    {
        failed = true;
        return false;
    }
    if (skipping)
    {
        while (pos < buf.size() && is_space(buf[pos]))
            ++pos;
        if (pos == buf.size())
        {
            eof = failed = true;
            return false;
        }
    }
    return true;
  }

  static bool is_space(char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\v' || c == '\f' || c == '\r';
  }

  const std::string& buf;
  size_t pos;
  bool skip = true;
  bool eof = false;
  bool failed = false;
};

// A buffer a caller of Position::fen may hand back once it is done with the
// returned string (the AtomicDB shim does, for every child it lists), so that
// the next FenOut on the same thread starts with that capacity instead of
// allocating: the heap is shared by every thread of the process.
inline std::string& fenout_spare() {
  thread_local std::string spare;
  return spare;
}

class FenOut {
public:
  // At most one allocation for any FEN of an 8x8 board, none with a spare.
  FenOut() : s(std::move(fenout_spare())) { s.clear(); s.reserve(96); }
  FenOut& operator<<(char c) { s.push_back(c); return *this; }
  FenOut& operator<<(signed char c) { s.push_back(char(c)); return *this; }
  FenOut& operator<<(unsigned char c) { s.push_back(char(c)); return *this; }
  FenOut& operator<<(const char* p) { s += p; return *this; }
  FenOut& operator<<(const std::string& t) { s += t; return *this; }
  template<typename T, typename std::enable_if<std::is_integral<T>::value || std::is_enum<T>::value, int>::type = 0>
  FenOut& operator<<(T v) {
    // An unscoped enum is promoted as ostream would promote it.
    const auto n = +v;
    // The runs of empty squares and most counters have one digit: to_string
    // goes through vsnprintf with the musl toolchain (1-Jan-2027: a fifth of
    // the time of a mate proof).
    if (n >= 0 && n <= 9)
        s.push_back(char('0' + int(n)));
    else
        s += std::to_string(n);
    return *this;
  }
  // Position::fen calls it once, in its return statement: the text is moved
  // out rather than copied (ostringstream::str copies).
  std::string str() { return std::move(s); }

private:
  std::string s;
};

} // namespace Stockfish

#endif // #ifndef AV2_FENIO_H_INCLUDED
