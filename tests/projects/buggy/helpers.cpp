// Operations whose misuse only shows at run time.
void release(int* p) { delete[] p; }

int add(int a, int b) { return a + b; }

void bump(int* counter) {
    for (int i = 0; i < 1000; ++i) {
        ++*counter;
    }
}
