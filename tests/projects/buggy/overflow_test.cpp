// Adds past INT_MAX: UBSan reports signed-integer-overflow.
#include <climits>

int add(int a, int b);

int main(int argc, char**) {
    volatile int sum = add(INT_MAX, argc);
    (void)sum;
    return 0;
}
